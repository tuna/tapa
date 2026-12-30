//! A live AI Engine simulation against a stand-in `x86simulator`.
//!
//! The subprocess owns the simulator search path and temporary directory.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use frt::Simulator;
use frt_shm::SharedMemoryQueue;

/// Writes 33 three-word elements and one padding word on a two-word PLIO.
const SIMULATOR: &str = "#!/bin/sh
for arg in \"$@\"; do
  case $arg in
    --input-dir=*) dir=${arg#--input-dir=};;
    --output-dir=*) out=${arg#--output-dir=};;
  esac
done
test \"$dir/rtp.txt\" -ef rtp.txt || exit 1
mkdir -p \"$out/data\"
test \"$(cat rtp.txt)\" = \"42
12
42\" || exit 1
echo $$ > \"$0.pid\"
(seq 1 99; echo 0) | paste -d ' ' - - > \"$out/data/o.txt\"
";

fn manifest(interface: &str, element: u32, beat: u32, transfer: u32) -> serde_json::Value {
    let n = serde_json::json!({"name": "n", "index": 2});
    let mut doc = serde_json::json!({
        "simulator": "x86sim",
        "runtime_parameters": [n, {"name": "m", "index": 1}, n],
        "host_tasks": [{"inline":{"name":"","invokes":0}}],
        "gmios": [], "plios": []
    });
    doc[interface] = serde_json::json!([{
        "index": 0, "name": "o", "input": false,
        "element_words": element, "beat_words": beat, "transfer_words": transfer
    }]);
    doc
}

/// Invalid stream layouts must fail before a relay or frame pump starts.
#[test]
fn invalid_stream_bindings_fail_when_opening_the_package() {
    let package = tempfile::tempdir().expect("package");
    let reject = |doc: serde_json::Value| {
        std::fs::write(package.path().join("manifest.json"), doc.to_string()).expect("write");
        assert!(
            matches!(
                frt::open(package.path(), &Simulator::Verilator),
                Err(frt::FrtError::MetadataParse(_))
            ),
            "{doc}"
        );
    };
    for (interface, element, beat, transfer) in [
        ("plios", 0, 1, 1),
        ("plios", 1, 0, 1),
        ("plios", 1, 1, 0),
        ("plios", 4, 2, 3), // Incomplete beat on an output.
        ("plios", 3, 3, 3), // No 96-bit PLIO.
        ("gmios", 2, 1, 1), // Incomplete element.
        ("gmios", 1, 1, 2), // More than one frame.
    ] {
        reject(manifest(interface, element, beat, transfer));
    }
    // `o` owns stream argument 0 and m is a scalar at index 1.
    for (name, index) in [("o", 3), ("second", 0), ("second", 1), ("./o", 3)] {
        let mut doc = manifest("plios", 1, 1, 1);
        let mut other = doc["plios"][0].clone();
        other["name"] = name.into();
        other["index"] = index.into();
        doc["plios"].as_array_mut().unwrap().push(other);
        reject(doc);
    }
}

/// No replay worker may touch a stream until all its bindings are usable.
#[test]
fn replay_validates_queues_before_recording() {
    let root = tempfile::tempdir().expect("package");
    let mut manifest = manifest("plios", 1, 1, 1);
    manifest["simulator"] = "aiesim".into();
    manifest["runtime_parameters"] = serde_json::json!([]);
    let mut other = manifest["plios"][0].clone();
    other["index"] = 1.into();
    other["name"] = "input".into();
    other["input"] = true.into();
    manifest["plios"].as_array_mut().expect("plios").push(other);
    std::fs::write(root.path().join("manifest.json"), manifest.to_string()).expect("manifest");
    let mut device = frt::open(root.path(), &Simulator::Verilator).expect("open");
    let output = SharedMemoryQueue::create(1, 5).expect("queue");
    let narrow = SharedMemoryQueue::create(1, 4).expect("no flag byte");
    output.try_push(&[37, 0, 0, 0, 0]).expect("first word");
    for (index, queue) in [(0, &output), (1, &narrow)] {
        device
            .set_stream_arg(index, &queue.path().to_string_lossy())
            .expect("bind");
    }
    let error = device.exec().expect_err("short slot");
    assert!(error.to_string().contains("too narrow"), "{error}");

    // The output records software expectations, so both workers read.
    device
        .set_stream_arg(1, &output.path().to_string_lossy())
        .expect("alias input");
    let error = device.exec().expect_err("two replay readers");
    assert!(error.to_string().contains("readers"), "{error}");
    assert!(output.is_full());
}

fn launch_live_relay() {
    let root = tempfile::tempdir().expect("temp dir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    let simulator = bin.join("x86simulator");
    std::fs::write(&simulator, SIMULATOR).expect("write simulator");
    std::fs::set_permissions(&simulator, std::fs::Permissions::from_mode(0o755))
        .expect("make simulator executable");
    let package = root.path().join("package");
    std::fs::create_dir_all(package.join("Work")).expect("package dir");
    std::fs::write(
        package.join("manifest.json"),
        manifest("plios", 3, 2, 2).to_string(),
    )
    .expect("write manifest");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&path));
    // No other test should inherit this simulator or its native-only run path.
    let tmp = root.path().join(std::ffi::OsStr::from_bytes(b"sim-\xff"));
    std::fs::create_dir_all(&tmp).expect("native temp dir");
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "live_completion_waits_for_output_but_cancellation_does_not",
        ])
        .env("FRT_AIE_TEST_PACKAGE", &package)
        .env("TMPDIR", tmp)
        .env("PATH", std::env::join_paths(paths).expect("PATH"))
        .status()
        .expect("launch simulation test");
    assert!(
        status.success() && simulator.with_extension("pid").is_file(),
        "simulator test did not run to completion ({status})"
    );
}

/// A host coroutine polls while its sibling consumes the output. Joining
/// the relay too early would block their shared worker.
#[test]
fn live_completion_waits_for_output_but_cancellation_does_not() {
    let Some(path) = std::env::var_os("FRT_AIE_TEST_PACKAGE") else {
        return launch_live_relay();
    };
    let package = std::path::Path::new(&path);
    let simulator = package.with_file_name("bin").join("x86simulator");

    // One slot: the relay fills it and then waits for the host.
    let queue = SharedMemoryQueue::create(1, 13).expect("queue");
    let mut device = frt::open(package, &Simulator::Xsim { legacy: false }).expect("open");
    device
        .set_stream_arg(0, &queue.path().to_string_lossy())
        .expect("bind output");
    device
        .set_scalar_arg(1, &12u32.to_le_bytes())
        .expect("bind m");
    device
        .set_scalar_arg(2, &42u32.to_le_bytes())
        .expect("bind n");
    let start = |device: &mut dyn frt::Device| {
        device.exec().expect("exec");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !queue.is_full() {
            assert!(Instant::now() < deadline, "no output");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::read_to_string(simulator.with_extension("pid"))
            .expect("simulator pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric pid")
    };

    let pid = start(&mut *device);
    let deadline = Instant::now() + Duration::from_secs(10);
    // SAFETY: getsid only queries the launcher's session.
    let session = |pid| unsafe { libc::getsid(pid) };
    // The queue stays full even after polling has reaped the simulator.
    while session(pid) == pid {
        assert!(!device.is_finished().expect("poll with a full queue"));
        assert!(Instant::now() < deadline, "child still running");
        std::thread::yield_now();
    }
    assert!(!device.is_finished().expect("relay still blocked"));
    let mut element = [0; 13];
    for i in (1..=99).step_by(3) {
        while !queue.pop_into(&mut element) {
            assert!(Instant::now() < deadline, "missing word {i}");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(element, [i, 0, 0, 0, i + 1, 0, 0, 0, i + 2, 0, 0, 0, 0]);
    }
    while !device.is_finished().expect("poll after drain") {
        assert!(Instant::now() < deadline, "relay still running");
        std::thread::yield_now();
    }
    device.finish().expect("finish drained launch");

    // The fourth word of the last two beats is padding, never data.
    std::fs::write(&simulator, SIMULATOR.replace("seq 1 99; echo 0", "seq 1 4")).unwrap();
    device.exec().expect("start");
    let error = device.finish().expect_err("nonzero partial element");
    assert!(
        error.to_string().contains("output `o` ends with 1 of 3"),
        "{error}"
    );
    assert!(queue.pop_into(&mut element));

    // A bad output can prevent the software task from sending the next
    // input. Report the relay error even while the simulator waits for it.
    let broken = SIMULATOR.replace("seq 1 99; echo 0", "echo 4294967296");
    std::fs::write(&simulator, format!("{broken}exec sleep 60\n")).expect("bad word");
    device.exec().expect("start");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !device.is_finished().expect("poll broken relay") {
        assert!(
            Instant::now() < deadline,
            "still waiting for a failed relay"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let error = device.finish().expect_err("broken relay");
    assert!(error.to_string().contains("4294967296"), "{error}");

    // This time interrupt an active simulator with its relay blocked.
    std::fs::write(&simulator, format!("{SIMULATOR}exec sleep 60\n")).expect("hold simulator");
    let pid = start(&mut *device);
    assert_eq!(session(pid), pid, "isolated session");

    // A second launch must not orphan the child with its blocked relay.
    assert!(device.exec().is_err());
    let (killed, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = killed.send(device.kill().map_err(|error| error.to_string()));
    });
    result
        .recv_timeout(Duration::from_secs(10))
        .expect("kill must return though the host takes no more output")
        .expect("kill");
}
