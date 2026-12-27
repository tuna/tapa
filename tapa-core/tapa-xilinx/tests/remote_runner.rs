//! `SshSession` end to end through a stand-in `ssh` that runs the
//! remote command on this machine: the upload, path relocation, remote
//! script, and download stages all execute for real, with no live host.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Once;

use camino::Utf8PathBuf;
use tapa_xilinx::{RemoteConfig, SshSession, ToolInvocation, ToolRunner};

/// `ssh [-o K=V | -p N | -i KEY | -O OP]... TARGET COMMAND...`, run locally
/// the way sshd hands COMMAND to the login shell.
const FAKE_SSH: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    -o|-p|-i) shift 2 ;;
    -O) exit 0 ;;
    *) break ;;
  esac
done
shift
# Print more than a pipe can hold before consuming any upload.
case "$*" in
  *"tar -xzf -"*) timeout 15 head -c 2M /dev/zero >&2 || exit 71 ;;
esac
exec sh -c "$*"
"#;

// Read a graph platform through a path relative to its descriptor.
// The neighboring file exists locally and must stay out of the upload.
const FAKE_AIECOMPILER: &str = r#"#!/bin/sh
set -eu
for arg do
  case "$arg" in --platform=*) xpfm=${arg#--platform=} ;; esac
done
platform=${xpfm%/*}
test ! -e "$platform/../unrelated"
cp "$platform/$(cat "$xpfm")" libadf.a
"#;

fn install_fake_ssh() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let bin = tempfile::Builder::new()
            .prefix("fake-ssh")
            .tempdir()
            .expect("fake ssh dir")
            .keep();
        for (name, script) in [("ssh", FAKE_SSH), ("aiecompiler", FAKE_AIECOMPILER)] {
            let tool = bin.join(name);
            std::fs::write(&tool, script).expect("write fake tool");
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake tool");
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&path));
        // The only environment change in this test binary, made once before
        // any runner spawns `ssh`.
        std::env::set_var("PATH", std::env::join_paths(paths).expect("PATH"));
    });
}

/// A runner whose remote work dir and local tree both sit under `root`,
/// which contains a space so every quoting stage is exercised.
fn runner(root: &Utf8PathBuf) -> SshSession {
    install_fake_ssh();
    let cfg = RemoteConfig {
        host: "fake-host".into(),
        user: "tapa".into(),
        port: 22,
        key_file: None,
        xilinx_settings: None,
        work_dir: root.join("remote work").into_string(),
        ssh_control_dir: None,
        ssh_control_persist: "30m".into(),
        ssh_multiplex: false,
    };
    SshSession::new(cfg)
}

fn temp_root() -> (tempfile::TempDir, Utf8PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(temp.path().join("tapa root")).expect("UTF-8");
    std::fs::create_dir_all(root.join("local work")).expect("local work dir");
    (temp, root)
}

#[test]
fn aiecompiler_receives_the_selected_platform_directory() {
    use tapa_xilinx::tools::aie::{compile, AieCompileJob, AieDevice, AieTarget};
    use tapa_xilinx::{MockToolRunner, ToolOutput};

    let (_temp, root) = temp_root();
    let platform = root.join("platforms/selected");
    let xpfm = platform.join("../selected/board.xpfm");
    std::fs::create_dir_all(platform.join("hw")).unwrap();
    std::fs::write(root.join("board.xpfm"), "hw/board.xsa").unwrap();
    std::os::unix::fs::symlink("../../board.xpfm", &xpfm).unwrap();
    std::fs::write(platform.join("hw/board.xsa"), "hardware").unwrap();
    std::fs::write(root.join("platforms/unrelated"), "private").unwrap();

    // Exercise a relative descriptor without changing the other tests' cwd.
    let back: Utf8PathBuf = std::env::current_dir()
        .unwrap()
        .ancestors()
        .skip(1)
        .map(|_| "..")
        .collect();
    let xpfm = back.join(xpfm.strip_prefix("/").unwrap());
    let job = AieCompileJob::builder()
        .graph_dir(root.join("local work"))
        .target(AieTarget::Hw)
        .device(AieDevice::Platform(xpfm))
        .build();
    let local = MockToolRunner::new();
    local.push_ok("aiecompiler", ToolOutput::default());
    compile(&local, &job).expect("local AI Engine command");
    let selected = platform.canonicalize_utf8().unwrap().join("board.xpfm");
    assert!(local.calls()[0]
        .local_args()
        .contains(&format!("--platform={selected}")));

    compile(&runner(&root), &job).expect("remote AI Engine build");
    assert_eq!(
        std::fs::read_to_string(job.graph_dir.join("libadf.a")).unwrap(),
        "hardware"
    );
}

#[test]
fn a_failed_tool_reports_its_own_failure_not_a_missing_download() {
    let (_temp, root) = temp_root();
    let work = root.join("local work");
    let mut inv = ToolInvocation::new("sh")
        .arg("-c")
        .arg("echo 'ERROR: the real diagnostic' >&2; exit 3");
    inv.cwd = Some(work.clone());
    inv.downloads.push(work.join("never-written.xclbin"));

    let out = runner(&root)
        .run(&inv)
        .expect("a tool failure is a tool output, not a transfer error");
    assert_eq!(out.exit_code, 3);
    assert!(out.stderr.contains("the real diagnostic"), "{}", out.stderr);
}

/// ssh exits 255 for its own failures and forwards a tool's status
/// otherwise, so a tool whose own log says "Broken pipe" failed once: it
/// must neither be run again nor be reported as a lost SSH connection.
#[test]
fn a_tool_failure_mentioning_a_broken_pipe_is_not_retried() {
    let (_temp, root) = temp_root();
    let work = root.join("local work");
    let runs = root.join("runs");
    let mut inv = ToolInvocation::new("sh").arg("-c").arg(format!(
        "echo run >> '{runs}'; echo 'ERROR: write failed: Broken pipe' >&2; exit 1"
    ));
    inv.cwd = Some(work);

    let out = runner(&root)
        .run(&inv)
        .expect("a tool failure is a tool output, not an SSH error");
    assert_eq!(out.exit_code, 1);
    assert!(out.stderr.contains("Broken pipe"), "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(&runs).expect("runs"), "run\n");
}

#[test]
fn successful_tool_outputs_are_downloaded_to_their_own_paths() {
    let (_temp, root) = temp_root();
    let work = root.join("local work");
    // Fill the upload pipe while ssh is still printing diagnostics.
    let input: Vec<_> = (0_u32..1 << 18).flat_map(u32::to_le_bytes).collect();
    std::fs::write(work.join("input.bin"), &input).expect("input");
    let mut inv = ToolInvocation::new("sh")
        .arg("-c")
        .arg("mkdir -p 'out dir' && cp input.bin 'out dir/result.bin' && echo done > log");
    inv.cwd = Some(work.clone());
    inv.downloads
        .extend([work.join("out dir"), work.join("log")]);

    let out = runner(&root).run(&inv).expect("remote run");
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(work.join("log")).unwrap(), "done\n");
    let output = std::fs::read(work.join("out dir/result.bin")).expect("downloaded");
    assert!(
        output.iter().eq(&input),
        "archive round trip changed the bytes"
    );
}

#[test]
fn a_successful_tool_missing_its_output_is_an_error() {
    let (_temp, root) = temp_root();
    let work = root.join("local work");
    let mut inv = ToolInvocation::new("true");
    inv.cwd = Some(work.clone());
    inv.downloads.push(work.join("never-written.xclbin"));

    runner(&root)
        .run(&inv)
        .expect_err("a requested output the tool did not write must not pass silently");
}
