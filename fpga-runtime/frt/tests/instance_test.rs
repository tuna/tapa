use frt::{BufferAccess, HostBuffer, Simulator};
#[cfg(target_os = "linux")]
use frt_cosim::{context::CosimContext, metadata::KernelSpec};
#[cfg(target_os = "linux")]
use frt_shm::control::{Reply, Request, REPLY_BYTES};
use frt_shm::SharedMemoryQueue;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../frt-cosim/tests/common/archive.rs"]
mod archive;
use archive::write_archive;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("frt crate has parent")
        .to_path_buf()
}

fn ensure_verilator() -> bool {
    if let Some(bin) = std::env::var_os("VERILATOR_BIN") {
        // env_remove: Verilator's Perl frontend consumes VERILATOR_BIN to
        // pick its backend; pointed at a wrapper it re-execs itself forever.
        let status = Command::new(&bin)
            .arg("--version")
            .env_remove("VERILATOR_BIN")
            .status()
            .unwrap_or_else(|error| {
                panic!("failed to run VERILATOR_BIN={}: {error}", bin.display())
            });
        assert!(
            status.success(),
            "VERILATOR_BIN={} exited with {status}",
            bin.display()
        );
        return true;
    }
    let found = Command::new("verilator")
        .arg("--version")
        .status()
        .is_ok_and(|s| s.success());
    if !found {
        eprintln!("skipping: verilator not found in PATH");
    }
    found
}

fn ensure_dpi_lib_built(variant: &str) -> PathBuf {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
    // Cargo tests build test executables, which can leave an older cdylib
    // beside them. Ask Cargo to check the library in the running test's
    // target directory, including when --target-dir relocates it.
    let exe = std::env::current_exe().expect("test executable path");
    let profile = exe.ancestors().nth(2).expect("test under <profile>/deps");
    let mut build = Command::new("cargo");
    let package = format!("frt-dpi-{variant}");
    build
        .args(["build", "-p", &package, "--target-dir"])
        .arg(profile.parent().expect("Cargo target directory"))
        .current_dir(workspace_root());
    if !profile.ends_with("debug") {
        build.arg("--profile").arg(profile.file_name().unwrap());
    }
    let status = build.status().expect("spawn cargo build for DPI library");
    assert!(status.success(), "failed to build {package}");
    let library = profile.join(format!("{DLL_PREFIX}frt_dpi_{variant}{DLL_SUFFIX}"));
    assert!(library.is_file(), "missing {}", library.display());
    library
}

fn manual_kernel(ext: &str, entries: &[(&str, &str)]) -> PathBuf {
    let dir = workspace_root().join("target/frt-tests");
    std::fs::create_dir_all(&dir).expect("create persisted test artifact directory");
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!(
        "manual_kernel_{}_{timestamp}.{ext}",
        std::process::id()
    ));
    write_archive(&path, entries);
    path
}

fn make_manual_zip() -> PathBuf {
    let state = include_str!("fixtures/manual_zip/tapa.json");
    let rtl = concat!(
        "`ifdef ENABLE_MANUAL\n",
        include_str!("fixtures/manual_zip/rtl/manual_hls_top.v"),
        "\n`endif\n",
    );
    manual_kernel(
        "zip",
        &[
            ("tapa.json", state),
            // This definition must precede its user despite the file names.
            ("rtl/options.v", "`define ENABLE_MANUAL\n"),
            ("rtl/manual_hls_top.v", rtl),
        ],
    )
}

fn make_manual_xo() -> PathBuf {
    let kernel = include_str!("fixtures/manual_xo/kernel.xml");
    let control = include_str!("fixtures/manual_xo/s_axi_control.v");
    let rtl = include_str!("fixtures/manual_xo/rtl/manual_vitis_top.v");
    manual_kernel(
        "xo",
        &[
            ("kernel.xml", kernel),
            ("s_axi_control.v", control),
            ("rtl/manual_vitis_top.v", rtl),
        ],
    )
}

fn pack_stream_elem_u32(value: u32, eot: bool) -> [u8; 5] {
    let mut bytes = [0u8; 5];
    bytes[..4].copy_from_slice(&value.to_le_bytes());
    bytes[4] = u8::from(eot);
    bytes
}

// The DUT reads 7, fills the free slot with its result, then reads 8
// to release the slot needed by its pending EoT. No host timing involved.
fn manual_loopback() -> SharedMemoryQueue {
    let queue = SharedMemoryQueue::create(2, 8).expect("loopback queue");
    for word in [7, 8] {
        queue.try_push(&[word, 0, 0, 0, 0, 0, 0, 0]).expect("input");
    }
    queue
}

fn check_manual_stream_output(queue: &SharedMemoryQueue) {
    // u<17> occupies four host bytes, then EOS and three bytes of object padding.
    let mut token = [0xff; 8];
    assert!(queue.pop_into(&mut token), "missing 17-bit payload");
    assert_eq!(
        token,
        [0x45, 0x23, 0x01, 0, 0, 0, 0, 0],
        "17-bit payload must preserve data and zero host padding"
    );
    assert!(queue.pop_into(&mut token), "missing 17-bit EoT");
    assert_eq!(
        token,
        [0, 0, 0, 0, 1, 0, 0, 0],
        "EoT must occupy the host flag byte with zero payload and padding"
    );
    assert!(queue.is_empty(), "output stream contains duplicate tokens");
}

const INITIAL_WORD: u32 = 10;

fn run_manual_mmap(path: &Path, bind: impl FnOnce(&mut dyn frt::Device)) -> u32 {
    let mut mmap_word = [INITIAL_WORD];
    let mut instance = frt::open(path, &Simulator::Verilator).expect("open cosim instance");

    // SAFETY: the array outlives the instance and is idle during transfers.
    let buffer = unsafe {
        HostBuffer::from_raw_parts(
            mmap_word.as_mut_ptr().cast(),
            std::mem::size_of_val(&mmap_word),
            BufferAccess::ReadWrite,
        )
    }
    .expect("mmap word");
    instance.set_buffer_arg(0, buffer).expect("set mmap arg");

    bind(instance.as_mut());
    instance.write_to_device().expect("write_to_device");
    instance.exec().expect("exec");
    instance.read_from_device().expect("read_from_device");
    instance.finish().expect("finish");

    mmap_word[0]
}

#[test]
fn open_cosim_verilator_zip_mmap_stream_roundtrip() {
    if !ensure_verilator() {
        return;
    }
    ensure_dpi_lib_built("verilator");

    let zip_path = make_manual_zip();
    let loopback = manual_loopback();
    let end_queue = SharedMemoryQueue::create(2, 2).expect("end queue");
    end_queue.try_push(&[0, 1]).expect("push 7-bit EoT");
    let result = run_manual_mmap(&zip_path, |instance| {
        for index in [1, 2, 3] {
            instance
                .set_stream_arg(index, &loopback.path().to_string_lossy())
                .expect("bind loopback");
        }
        let err = instance.exec().expect_err("two readers");
        assert!(err.to_string().contains("readers"), "{err}");
        instance
            .set_stream_arg(2, &end_queue.path().to_string_lossy())
            .expect("bind 7-bit input");
    });
    assert_eq!(result, 17);
    assert!(end_queue.is_empty(), "7-bit EoT was not consumed");
    check_manual_stream_output(&loopback);
}

#[cfg(target_os = "linux")]
fn run_xsim_manual_roundtrip(monitor: &str) {
    use frt_cosim::metadata::{load_spec, ArgKind};

    if !ensure_verilator() {
        return;
    }
    let (mut spec, _extracted) = load_spec(&make_manual_zip()).expect("load manual kernel");
    // Exercise a non-power-of-two host payload and ignore its padding.
    let ArgKind::Stream { width, .. } = &mut spec.args[2].kind else {
        panic!("expected the 7-bit input");
    };
    *width = 24;
    let mut ctx = CosimContext::new(&spec).expect("create cosim context");
    ctx.resize_buffer("a", 4)
        .expect("resize mmap")
        .as_mut_slice()
        .copy_from_slice(&INITIAL_WORD.to_le_bytes());
    let loopback = manual_loopback();
    for index in [1, 3] {
        ctx.bind_stream_path(&spec.args[index].name, &loopback.path().to_string_lossy())
            .expect("bind loopback");
    }
    ctx.streams[&spec.args[2].name]
        .queue
        .try_push(&[0, 0xf3, 0xaa, 1])
        .expect("push 7-bit EoT");

    run_xsim_testbench(&spec, &ctx, monitor).expect("Xsim mmap/stream roundtrip");
    assert_eq!(
        ctx.buffers["a"].segment.as_slice(),
        &17u32.to_le_bytes(),
        "Xsim must finish the mmap/stream work before exiting"
    );
    assert!(
        ctx.streams[&spec.args[2].name].queue.is_empty(),
        "7-bit EoT was not consumed"
    );
    check_manual_stream_output(&loopback);
}

// Bundled libc++ header directories of a staged LLVM toolchain: the
// arch-specific `include/<triple>/c++/v1` (carrying `__config_site`) and the
// generic `include/c++/v1`.
#[cfg(target_os = "linux")]
fn libcxx_include_dirs(dist: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dist.join("include")) {
        for entry in entries.flatten() {
            let dir = entry.path().join("c++/v1");
            if dir.is_dir() {
                dirs.push(dir);
            }
        }
    }
    dirs.push(dist.join("include/c++/v1"));
    dirs
}

// Locate `name` (`libc++.a`, `libc++abi.a`) under the staged toolchain's
// `lib`, which is laid out either flat or under an arch subdirectory.
#[cfg(target_os = "linux")]
fn libcxx_archive(dist: &Path, name: &str) -> Option<PathBuf> {
    let lib = dist.join("lib");
    let direct = lib.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(lib)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(name))
        .find(|path| path.is_file())
}

#[cfg(target_os = "linux")]
fn run_xsim_testbench(spec: &KernelSpec, ctx: &CosimContext, monitor: &str) -> Result<(), String> {
    let dpi_lib = ensure_dpi_lib_built("xsim");
    let mut tb = frt_cosim::tb::xsim::render_tb(spec, ctx).expect("render Xsim testbench");
    let end = tb.rfind("endmodule").expect("testbench module end");
    // Ring simulations wait for the host to signal shutdown. Bound those
    // in wall time so host scheduling cannot exhaust a cycle limit.
    if ctx.control.is_none() {
        tb.insert_str(
            end,
            "initial begin repeat (200) @(posedge ap_clk); \
            $fatal(1, \"cosimulation did not complete\"); end\n",
        );
    }
    tb.insert_str(end, monitor);
    let tmp = tempfile::tempdir().expect("testbench directory");
    let tb_path = tmp.path().join("tb.sv");
    std::fs::write(&tb_path, tb).expect("write Xsim testbench");
    let verilator =
        std::env::var_os("VERILATOR_BIN").map_or_else(|| PathBuf::from("verilator"), PathBuf::from);
    let verilator_root = std::env::var_os("VERILATOR_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            verilator
                .parent()?
                .parent()
                .filter(|root| root.join("include/verilated.h").exists())
                .map(PathBuf::from)
        });
    let verilator = std::fs::canonicalize(&verilator).unwrap_or(verilator);
    let mut build = Command::new(verilator);
    build
        .args([
            "--binary",
            "--timing",
            "--top-module",
            &format!("tb_{}", spec.top_name),
            "--timescale-override",
            "1ns/1ps",
            "-j",
            "2",
            "-CFLAGS",
            "-std=c++20",
            "-LDFLAGS",
        ])
        .arg(dpi_lib)
        .args(["-LDFLAGS", "-Wl,--export-dynamic"])
        .arg(&tb_path)
        .args(&spec.verilog_files)
        .env_remove("VERILATOR_BIN")
        .envs(
            verilator_root
                .into_iter()
                .map(|root| ("VERILATOR_ROOT", root)),
        )
        .current_dir(tmp.path());
    // Verilator's makefile hardcodes `CXX = c++` and appends its own -std
    // after -CFLAGS, so a --timing build is at the mercy of the sandbox's
    // default compiler, while the generated timing code needs C++20
    // coroutines: the CI image's GCC 7 cannot even parse -std=c++20, and its
    // libstdc++ has no <coroutine> header at all. When Bazel stages the LLVM
    // toolchain, override the build to use its clang++ and bundled libc++.
    if let Some(dist) = std::env::var_os("FRT_XSIM_LLVM_DIST") {
        let dist = PathBuf::from(dist);
        let cxx = dist.join("bin/clang++");
        assert!(cxx.is_file(), "staged clang++ missing: {}", cxx.display());
        let libcxx = libcxx_archive(&dist, "libc++.a").expect("bundled libc++.a");
        let libcxxabi = libcxx_archive(&dist, "libc++abi.a").expect("bundled libc++abi.a");
        build
            .arg("-MAKEFLAGS")
            .arg(format!("CXX={0} LINK={0} CFG_CXXFLAGS_STD=", cxx.display()));
        build.arg("-CFLAGS").arg("-nostdinc++");
        for dir in libcxx_include_dirs(&dist) {
            build.arg("-CFLAGS").arg("-isystem").arg("-CFLAGS").arg(dir);
        }
        build
            .arg("-LDFLAGS")
            .arg(libcxx)
            .arg("-LDFLAGS")
            .arg(libcxxabi);
    }
    let build = build.output().expect("build Xsim testbench with Verilator");
    assert!(
        build.status.success(),
        "Xsim testbench build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let child = Command::new(tmp.path().join(format!("obj_dir/Vtb_{}", spec.top_name)))
        .env(frt_shm::env::TAPA_DPI_CONFIG, ctx.dpi_config_json())
        .current_dir(tmp.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run Xsim testbench");
    let run = finish_testbench(child, ctx, None);
    if run.status.success() {
        return Ok(());
    }
    Err(format!(
        "Xsim testbench failed:\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    ))
}

#[test]
#[cfg(target_os = "linux")]
fn xsim_write_response_survives_ready_withdrawal() {
    // Drive the DUT register so both endpoints see the same readiness. Change
    // it only on falling edges: the WLAST edge sees BREADY=1 and BVALID=0,
    // then the response must remain pending while BREADY is withdrawn.
    run_xsim_manual_roundtrip(
        r#"
initial begin : stall_write_response
  logic [64:0] accepted_id;
  wait (ap_rst_n);
  @(negedge ap_clk);
  force dut.m_axi_a_BREADY = 1'b1;
  do @(negedge ap_clk); while (!(dut.m_axi_a_AWVALID && dut.m_axi_a_AWREADY));
  accepted_id = dut.m_axi_a_AWID;
  do @(negedge ap_clk); while (!(dut.m_axi_a_WVALID && dut.m_axi_a_WREADY && dut.m_axi_a_WLAST));
  if (dut.m_axi_a_BVALID) $fatal(1, "write response arrived before WLAST");
  @(negedge ap_clk);
  force dut.m_axi_a_BREADY = 1'b0;
  if (!dut.m_axi_a_BVALID || dut.m_axi_a_BID != accepted_id)
    $fatal(1, "write response missing after WLAST");
  repeat (2) begin
    @(negedge ap_clk);
    if (!dut.m_axi_a_BVALID || dut.m_axi_a_BID != accepted_id)
      $fatal(1, "write response withdrawn before BVALID/BREADY handshake");
  end
  force dut.m_axi_a_BREADY = 1'b1;
  @(negedge ap_clk);
  if (dut.m_axi_a_BVALID)
    $fatal(1, "write response duplicated after BVALID/BREADY handshake");
  // Releasing a forced register retains its last value until its next write.
  // Restore inactive readiness before the DUT starts its second transaction.
  force dut.m_axi_a_BREADY = 1'b0;
  release dut.m_axi_a_BREADY;
end
"#,
    );
}

#[test]
#[cfg(target_os = "linux")]
fn xsim_completion_is_sampled_on_rising_edge() {
    // Generated child FSMs sample done on rising edges. A combinational pulse
    // strictly between those edges must leave the mmap/stream work running.
    run_xsim_manual_roundtrip(
        "
initial begin : completion_glitch
  // Synchronous reset must ignore power-up traffic.
  force dut.s_s_read = 1'b1;
  force dut.result_s_write = 1'b1;
  force dut.m_axi_a_ARVALID = 1'b1;
  repeat (2) @(negedge ap_clk);
  release dut.s_s_read;
  release dut.result_s_write;
  release dut.m_axi_a_ARVALID;
  wait (ap_start);
  @(negedge ap_clk);
  force dut.ap_done = 1'b1;
  #1;
  force dut.ap_done = 1'b0;
  @(negedge ap_clk);
  release dut.ap_done;
end
",
    );
}

#[cfg(target_os = "linux")]
const CONTROL_REPLIES: [Reply; 2] = [Reply::Value(2), Reply::Done];

#[cfg(target_os = "linux")]
fn run_testbench(spec: &KernelSpec, ctx: &CosimContext, xsim: bool) -> Result<(), String> {
    use frt_cosim::runner::{verilator::VerilatorRunner, SimRunner};

    if xsim {
        return run_xsim_testbench(spec, ctx, "");
    }
    let dir = tempfile::tempdir().expect("testbench directory");
    let dpi_lib = dir.path().join("DPI #1.so");
    std::os::unix::fs::symlink(ensure_dpi_lib_built("verilator"), &dpi_lib).expect("DPI link");
    let runner = VerilatorRunner { dpi_lib };
    // Even an empty executable with a newer timestamp can satisfy make.
    let stale = dir.path().join("obj_dir");
    std::fs::create_dir_all(&stale).expect("old build");
    std::fs::File::create(stale.join(format!("V{}", spec.top_name)))
        .expect("stale executable")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .expect("future timestamp");
    let simulation = runner
        .spawn(spec, ctx, dir.path())
        .expect("start Verilator");
    let status = finish_testbench(simulation.child, ctx, Some(10)).status;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Verilator failed: {status}"))
    }
}

#[cfg(target_os = "linux")]
fn finish_testbench(
    mut child: std::process::Child,
    ctx: &CosimContext,
    default_timeout_secs: Option<u64>,
) -> std::process::Output {
    let control = ctx.control.as_ref().map(|control| {
        let replies = SharedMemoryQueue::open(&control.entry().replies).expect("replies");
        (control, replies)
    });
    // Rings need host-driven shutdown within 5s on both backends. Otherwise
    // Xsim uses its cycle limit and Verilator supplies a wall clock limit.
    if let Some(seconds) = control.as_ref().map(|_| 5).or(default_timeout_secs) {
        let start = std::time::Instant::now();
        let mut finished = false;
        while child.try_wait().expect("poll simulator").is_none() {
            // Wait for the queued read and kernel completion, in either order.
            if let Some((control, replies)) = &control {
                if !finished && replies.head_tail().1 >= CONTROL_REPLIES.len() as u64 {
                    finished = control.try_finish();
                }
            }
            if start.elapsed().as_secs() >= seconds {
                child.kill().expect("stop stalled simulator");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    child.wait_with_output().expect("testbench output")
}

#[test]
#[cfg(target_os = "linux")]
fn control_handshakes_accept_independent_writes_and_concurrent_reads() {
    if !ensure_verilator() {
        return;
    }
    let (mut spec, _dir) =
        frt_cosim::metadata::load_spec(&make_manual_xo()).expect("load manual XO");
    // Enable the same live register access a frame ring uses.
    spec.rings.push((
        0,
        tapa_ir::Ring {
            port: "a".into(),
            input: true,
            frame: 1,
            slots: 2,
        },
    ));
    let transfer = |xsim, offset| -> Result<(), String> {
        let mut ctx = CosimContext::new(&spec).expect("create cosim context");
        ctx.resize_buffer("a", 4).expect("resize mmap");
        // A 32-bit XML bus uses the low lanes even at offset four on
        // the padded 64-bit pins.
        ctx.buffers.get_mut("a").unwrap().base_addr += 4;
        ctx.streams["s"]
            .queue
            .try_push(&pack_stream_elem_u32(7, false))
            .expect("push input");
        ctx.scalars.insert(2, 2u32.to_le_bytes().to_vec());
        let queues = ctx.control.as_ref().expect("control").entry();
        SharedMemoryQueue::open(&queues.requests)
            .expect("requests")
            .try_push(&Request::Read { offset }.encode())
            .expect("queue read");
        run_testbench(&spec, &ctx, xsim)?;
        let replies = SharedMemoryQueue::open(&queues.replies).expect("replies");
        let mut reply = [0; REPLY_BYTES];
        let values = CONTROL_REPLIES.map(|_| {
            assert!(replies.pop_into(&mut reply));
            Reply::decode(&reply).expect("valid reply")
        });
        assert!(
            CONTROL_REPLIES.iter().all(|event| values.contains(event)),
            "{values:?}"
        );
        assert!(replies.is_empty());
        assert_eq!(ctx.buffers["a"].segment.as_slice(), &9u32.to_le_bytes());
        Ok(())
    };
    for xsim in [true, false] {
        // Read back the scalar through a nine-bit port even though all
        // startup writes fit eight bits. A higher bit must not alias it.
        transfer(xsim, 0x11c).expect("control transfers");
        let error = transfer(xsim, 0x31c).expect_err("aliased control read");
        let reason = if xsim {
            "exceeds 9 address bits"
        } else {
            "exit status: 1"
        };
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn open_cosim_verilator_xo_mmap_axis_roundtrip() {
    if !ensure_verilator() {
        return;
    }
    ensure_dpi_lib_built("verilator");

    let xo_path = make_manual_xo();
    let stream_q = SharedMemoryQueue::create(16, 5).expect("create stream shm queue");
    stream_q
        .try_push(&pack_stream_elem_u32(7, false))
        .expect("push stream word");
    let result = run_manual_mmap(&xo_path, |instance| {
        instance
            .set_scalar_arg(2, &2u64.to_le_bytes())
            .expect("set scalar arg");
        instance
            .set_stream_arg(1, &stream_q.path().to_string_lossy())
            .expect("set stream shm path");
    });
    assert_eq!(result, 19);
}

#[test]
fn open_cosim_verilator_axis_handshakes_use_settled_inputs() {
    if !ensure_verilator() {
        return;
    }
    ensure_dpi_lib_built("verilator");

    let tmp = tempfile::tempdir().expect("archive directory");
    let xo_path = tmp.path().join("axis_handshake.xo");
    // Queue keys are literal UTF-8 data, independent of the AXIS pins.
    let xml = r#"<root><kernel name="axis_handshake"><ports>
  <port name="s" mode="read_only" dataWidth="32"/>
  <port name="result" mode="write_only" dataWidth="32"/>
</ports><args>
  <arg name="src\123 &quot;µ&quot;" addressQualifier="4" id="0" port="s" depth="2"/>
  <arg name="sum%done" addressQualifier="4" id="1" port="result" depth="1"/>
</args></kernel></root>"#;
    let rtl = include_str!("../../../tapa-core/testdata/rtl/axis_handshake.v");
    write_archive(
        &xo_path,
        &[
            ("kernel.xml", xml),
            ("rtl/axis_handshake.Sv", rtl),
            // The nested header occupies the wrapper name, the source
            // its filename. The model library must not shadow the root.
            (
                "rtl/tb.sv",
                "`include \"taken.svh\"\n`include \"ip/taken.svh\"\n",
            ),
            ("rtl/taken.svh", "`define LAST_BIT 7\n"),
            (
                "rtl/ip/taken.svh",
                "module tb_axis_handshake(input [`LAST_BIT:0] x); endmodule",
            ),
        ],
    );

    let input = SharedMemoryQueue::create(2, 5).expect("input queue");
    input
        .try_push(&pack_stream_elem_u32(1, false))
        .expect("first input");
    input
        .try_push(&pack_stream_elem_u32(2, true))
        .expect("second input");
    // A single output slot forces the second transfer to wait for host readback.
    let output = SharedMemoryQueue::create(1, 5).expect("output queue");
    let mut instance = frt::open(&xo_path, &Simulator::Verilator).expect("open instance");
    instance
        .set_stream_arg(0, &input.path().to_string_lossy())
        .expect("bind input");
    instance
        .set_stream_arg(1, &output.path().to_string_lossy())
        .expect("bind output");
    instance.exec().expect("execute");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut received = Vec::new();
    let completed = loop {
        let mut token = [0u8; 5];
        while output.pop_into(&mut token) {
            received.push(token);
        }
        if instance.is_finished().expect("poll simulation") {
            while output.pop_into(&mut token) {
                received.push(token);
            }
            break true;
        }
        if std::time::Instant::now() >= deadline {
            instance.kill().expect("stop timed-out simulation");
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    instance.finish().expect("finish simulation");

    assert!(completed, "AXIS transfers did not finish: {received:?}");
    assert!(input.is_empty(), "an input token was not consumed");
    assert_eq!(
        received,
        [
            pack_stream_elem_u32(1, false),
            pack_stream_elem_u32(3, true)
        ],
        "every settled AXIS handshake must transfer its payload exactly once"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn cosim_aligned_narrow_incr_bursts_use_requested_bytes_and_bus_lanes() {
    use frt_cosim::metadata::{ArgKind, ArgSpec, Mode};

    if !ensure_verilator() {
        return;
    }
    let arg = ArgSpec::new(
        0,
        "a".into(),
        ArgKind::Mmap {
            data_width: 64,
            addr_width: 64,
        },
    );
    let mut spec = KernelSpec::new("narrow_axi_incr".into(), Mode::Hls, vec![arg]);
    spec.verilog_files.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tapa-core/testdata/rtl/narrow_axi_incr.v"),
    );
    let initial = [
        0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55, 0xcc, 0xbb, 0xaa,
    ];
    let expected = [
        0xd4, 0x33, 0xb2, 0x11, 0x18, 0x07, 0xf6, 0xe5, 0x5c, 0xbb, 0x3a,
    ];
    let mut failures = Vec::new();
    for xsim in [false, true] {
        let mut ctx = CosimContext::new(&spec).expect("cosim context");
        // The last four-byte beat reads three bytes and a zero. Its masked
        // write must update both enabled bytes and preserve the middle byte.
        ctx.resize_buffer("a", initial.len())
            .expect("resize mmap")
            .as_mut_slice()
            .copy_from_slice(&initial);
        let name = if xsim { "Xsim" } else { "Verilator" };
        if let Err(error) = run_testbench(&spec, &ctx, xsim) {
            failures.push(error);
        } else if ctx.buffers["a"].segment.as_slice() != expected {
            failures.push(format!(
                "{name} corrupted selected lanes or inactive bytes: {:?}",
                ctx.buffers["a"].segment.as_slice()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
