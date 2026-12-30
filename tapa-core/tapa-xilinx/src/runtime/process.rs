//! Subprocess abstraction: the `ToolRunner` trait plus the local
//! `std::process`-backed implementation and a test-only mock.
//!
//! Every tool wrapper speaks through this trait so unit tests never
//! need `vitis_hls` or `vivado` on the host.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use camino::Utf8PathBuf;

use crate::error::{Result, XilinxError};
use crate::ToolValue;

#[derive(Debug, Clone, Default)]
pub struct ToolInvocation {
    pub program: String,
    pub args: Vec<ToolValue>,
    pub env: HashMap<String, ToolValue>,
    pub cwd: Option<Utf8PathBuf>,
    pub uploads: Vec<Utf8PathBuf>,
    pub downloads: Vec<Utf8PathBuf>,
}

impl ToolInvocation {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn arg(mut self, arg: impl Into<ToolValue>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// A two-argument option preserves its value's path metadata.
    #[must_use]
    pub(crate) fn option(self, name: &str, value: impl Into<ToolValue>) -> Self {
        self.arg(name).arg(value)
    }

    /// Stage every path embedded in an input argument, including paths
    /// following literal option prefixes.
    #[must_use]
    pub fn input_arg(mut self, value: ToolValue) -> Self {
        self.uploads.extend(value.paths().map(ToOwned::to_owned));
        self.arg(value)
    }

    /// Download every path embedded in an output argument.
    #[must_use]
    pub fn output_arg(mut self, value: ToolValue) -> Self {
        self.downloads.extend(value.paths().map(ToOwned::to_owned));
        self.arg(value)
    }

    #[must_use]
    pub(crate) fn output_option(self, name: &str, value: ToolValue) -> Self {
        self.arg(name).output_arg(value)
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<ToolValue>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Keep Xilinx's shared `~/.Xilinx` state in this run's working
    /// directory. A typed HOME lets the remote runner remap both paths.
    #[must_use]
    pub(crate) fn with_cwd_and_home(mut self, dir: impl Into<Utf8PathBuf>) -> Self {
        let dir = dir.into();
        self.cwd = Some(dir.clone());
        self.env("HOME", ToolValue::path(dir))
    }

    /// The argv a local tool receives. Typed paths are made absolute against
    /// this process's cwd, the same reading the remote runner gives them, so a
    /// relative path still names its file once the tool runs in `cwd`.
    pub fn local_args(&self) -> Vec<String> {
        self.args.iter().map(ToolValue::render_local).collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait ToolRunner: Send + Sync {
    fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput>;
}

/// Local subprocess runner: inherits the parent process's environment.
/// For Xilinx tools, an existing `settings64.sh` under the applicable
/// `XILINX_*` root is sourced before execution; otherwise bare program names
/// resolve through the caller's `PATH`. `ToolInvocation::env` entries overlay
/// the inherited environment.
///
/// Remote env allowlisting lives in `SshSession` where the env
/// crosses a machine boundary. On a single host, the child sees the
/// parent shell's state. Standard input is closed: vendor tools are
/// non-interactive batch processes.
#[derive(Debug, Default)]
pub struct LocalToolRunner;

impl LocalToolRunner {
    pub const fn new() -> Self {
        Self
    }
}

/// Installation roots in precedence order for Vitis HLS tools and headers.
pub const HLS_ROOT_VARS: [&str; 2] = ["XILINX_HLS", "XILINX_VITIS"];

/// The tool a program string names, normalized: an invocation may spell it
/// as a bare name, an absolute path, or with a `.exe` suffix, and every
/// decision keyed on the tool must agree about which of those it is.
pub(crate) fn xilinx_tool_name(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .trim_end_matches(".exe")
}

/// Search installation roots in tool-specific order. An explicit blank
/// disables an inherited root while leaving later candidates available.
fn local_xilinx_settings(inv: &ToolInvocation) -> Option<PathBuf> {
    let roots: &[&str] = match xilinx_tool_name(&inv.program) {
        "vitis_hls" => &HLS_ROOT_VARS,
        "vivado" => &["XILINX_VIVADO", "XILINX_VITIS"],
        "v++" | "aiecompiler" => &["XILINX_VITIS"],
        "xclbinutil" => &["XILINX_VITIS", "XILINX_XRT"],
        _ => return None,
    };
    roots.iter().find_map(|&name| {
        let root = if let Some(value) = inv.env.get(name) {
            let value = value.to_string();
            (!value.trim().is_empty()).then(|| PathBuf::from(value))?
        } else {
            PathBuf::from(std::env::var_os(name).filter(|v| !v.is_empty())?)
        };
        if root.is_file() && root.extension().is_some_and(|ext| ext == "sh") {
            return Some(root);
        }
        let settings = root.join("settings64.sh");
        settings.is_file().then_some(settings)
    })
}

/// Vitis 2025.1+ removed the classic `vitis_hls` executable; the unified
/// `vitis-run` CLI evaluates the same classic HLS Tcl via
/// `--mode hls --tcl <file>`. Only rewrite when the resolved tool root
/// lacks `bin/vitis_hls` but ships `bin/vitis-run`, so every install
/// through 2024.2 keeps its tested entry point.
fn hls_needs_unified_rewrite(tool_root: &Path) -> bool {
    !tool_root.join("bin").join("vitis_hls").exists()
        && tool_root.join("bin").join("vitis-run").exists()
}

/// Translate classic `vitis_hls` argv to `vitis-run` argv: `-f <tcl>`
/// becomes `--tcl <tcl>` (in `vitis-run`, `-f` means `--platform`), and
/// `--mode hls` is always prepended. Other args pass through untouched.
pub(crate) fn unified_hls_args(mut args: Vec<String>) -> Vec<String> {
    let mut iter = args.iter_mut();
    while let Some(arg) = iter.next() {
        // Consume the filename even when it is `-f`. Leave a dangling
        // option in place for the tool to diagnose.
        if arg == "-f" && iter.next().is_some() {
            *arg = "--tcl".into();
        }
    }
    let mode = ["--mode".into(), "hls".into()];
    mode.into_iter().chain(args).collect()
}

fn spawn_local(inv: &ToolInvocation) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};

    let program = inv.program.as_str();
    let mut args = inv.local_args();
    let mut cmd;
    if let Some(settings) = local_xilinx_settings(inv) {
        // Positional parameters keep settings and argv out of the shell program.
        let script = r#"source "$1" && shift && exec "$@""#;
        cmd = Command::new("bash");
        cmd.args(["-c", script, "tapa-xilinx-settings"])
            .arg(&settings);
        if xilinx_tool_name(program) == "vitis_hls"
            && settings.parent().is_some_and(hls_needs_unified_rewrite)
        {
            cmd.arg("vitis-run");
            args = unified_hls_args(args);
        } else {
            cmd.arg(program);
        }
    } else if let Some(cwd) = inv
        .cwd
        .as_ref()
        .filter(|_| Path::new(program).is_relative() && program.contains(std::path::is_separator))
    {
        // Relative tools resolve from the tool directory on Unix and
        // the caller elsewhere. Scripts see the resolved path, binaries
        // retain the requested argv[0].
        let path = if cfg!(unix) {
            cwd.as_std_path().join(program)
        } else {
            PathBuf::from(program)
        };
        cmd = Command::new(if path.is_relative() {
            path.canonicalize()?
        } else {
            path
        });
        #[cfg(unix)]
        std::os::unix::process::CommandExt::arg0(&mut cmd, program);
    } else {
        cmd = Command::new(program);
    }
    // Preserve the inherited environment in key order before overlays.
    cmd.env_clear().envs(std::env::vars_os());
    for (key, value) in &inv.env {
        cmd.env(key, value.render_local());
    }
    if let Some(cwd) = &inv.cwd {
        cmd.current_dir(cwd);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

impl ToolRunner for LocalToolRunner {
    fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
        let child = spawn_local(inv).map_err(|e| XilinxError::ToolFailure {
            program: inv.program.clone(),
            code: -1,
            stderr: format!("cannot spawn the process: {e}"),
        })?;
        let out = child.wait_with_output()?;
        Ok(ToolOutput {
            exit_code: out.status.code().ok_or_else(|| XilinxError::ToolSignaled {
                program: inv.program.clone(),
            })?,
            stdout: String::from_utf8_lossy_owned(out.stdout),
            stderr: String::from_utf8_lossy_owned(out.stderr),
        })
    }
}

/// Mock tool runner for unit tests. Responses are matched on `program`
/// (FIFO). Attached download payloads are written to the file-system
/// before `run` returns.
#[derive(Default)]
pub struct MockToolRunner {
    responses: Mutex<Vec<Response>>,
    calls: Mutex<Vec<ToolInvocation>>,
}

type QueuedResult = std::result::Result<ToolOutput, (i32, String)>;

struct Response {
    program: String,
    result: QueuedResult,
    downloads: HashMap<Option<Utf8PathBuf>, Vec<u8>>,
}

impl MockToolRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a canned successful response for any next call to `program`.
    pub fn push_ok(&self, program: impl Into<String>, output: ToolOutput) {
        self.queue(program.into(), Ok(output));
    }

    pub fn push_failure(&self, program: impl Into<String>, code: i32, stderr: impl Into<String>) {
        self.queue(program.into(), Err((code, stderr.into())));
    }

    fn queue(&self, program: String, result: QueuedResult) {
        self.responses.lock().unwrap().push(Response {
            program,
            result,
            downloads: HashMap::new(),
        });
    }

    pub fn attach_download(&self, path: impl Into<Utf8PathBuf>, bytes: impl Into<Vec<u8>>) {
        self.attach(Some(path.into()), bytes.into());
    }

    /// Supply the invocation's sole declared download, including paths chosen
    /// by the caller at run time (e.g. a temporary staging directory).
    pub fn attach_output(&self, bytes: impl Into<Vec<u8>>) {
        self.attach(None, bytes.into());
    }

    fn attach(&self, path: Option<Utf8PathBuf>, bytes: Vec<u8>) {
        self.responses
            .lock()
            .unwrap()
            .last_mut()
            .expect("no mock response queued")
            .downloads
            .insert(path, bytes);
    }

    pub fn calls(&self) -> Vec<ToolInvocation> {
        self.calls.lock().unwrap().clone()
    }
}

impl ToolRunner for MockToolRunner {
    fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
        self.calls.lock().unwrap().push(inv.clone());
        let mut responses = self.responses.lock().unwrap();
        let idx = responses.iter().position(|r| r.program == inv.program);
        let Some(idx) = idx else {
            return Err(XilinxError::ToolFailure {
                program: inv.program.clone(),
                code: -1,
                stderr: format!(
                    "MockToolRunner: no response queued for ({}, {:?})",
                    inv.program, inv.args
                ),
            });
        };
        let resp = responses.remove(idx);
        for (path, bytes) in resp.downloads {
            let path = path.as_ref().unwrap_or_else(|| {
                let [output] = inv.downloads.as_slice() else {
                    panic!("attach_output needs exactly one download");
                };
                output
            });
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, bytes)?;
        }
        resp.result
            .map_err(|(code, stderr)| XilinxError::ToolFailure {
                program: resp.program,
                code,
                stderr,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl MockToolRunner {
        /// A completed tool returns its output even on nonzero exit.
        /// `push_failure` queues a runner error.
        pub(crate) fn push_exit(&self, program: &str, exit_code: i32, stdout: &str, stderr: &str) {
            self.push_ok(
                program,
                ToolOutput {
                    exit_code,
                    stdout: stdout.into(),
                    stderr: stderr.into(),
                },
            );
        }
    }

    #[test]
    fn mock_returns_queued_ok() {
        let runner = MockToolRunner::new();
        runner.push_exit("vivado", 0, "ok", "");
        let inv = ToolInvocation::new("vivado").arg("-mode").arg("batch");
        let out = runner.run(&inv).unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "ok");
    }

    #[test]
    fn mock_propagates_tool_failure() {
        let runner = MockToolRunner::new();
        runner.push_failure("vitis_hls", 1, "transient: TCP connection closed");
        let err = runner.run(&ToolInvocation::new("vitis_hls")).unwrap_err();
        assert!(matches!(err, XilinxError::ToolFailure { code: 1, .. }));
    }

    #[test]
    fn mock_writes_attached_downloads() {
        let tmp = tempfile::tempdir().unwrap();
        let dl = crate::util::utf8(tmp.path().join("nested").join("out.txt"));
        let runner = MockToolRunner::new();
        runner.push_ok("vitis_hls", ToolOutput::default());
        runner.attach_download(&dl, b"hello".to_vec());
        runner.run(&ToolInvocation::new("vitis_hls")).unwrap();
        assert_eq!(std::fs::read(&dl).unwrap(), b"hello");
    }

    #[test]
    fn local_runner_echo_roundtrip() {
        let runner = LocalToolRunner::new();
        let inv = ToolInvocation::new("/bin/sh")
            .arg("-c")
            .arg("printf hi; printf err 1>&2; exit 3");
        let out = runner.run(&inv).unwrap();
        assert_eq!(out.exit_code, 3);
        assert_eq!(out.stdout, "hi");
        assert_eq!(out.stderr, "err");
    }

    #[test]
    fn unified_hls_args_translates_dash_f_and_keeps_extras() {
        assert_eq!(
            unified_hls_args(["-f", "run_hls.tcl"].map(str::to_owned).into()),
            ["--mode", "hls", "--tcl", "run_hls.tcl"]
        );
        assert_eq!(
            unified_hls_args(["-l", "log", "-f", "-f", "-f"].map(str::to_owned).into()),
            ["--mode", "hls", "-l", "log", "--tcl", "-f", "-f"]
        );
        assert_eq!(unified_hls_args(vec![]), ["--mode", "hls"]);
    }

    #[test]
    fn hls_unified_rewrite_requires_vitis_run_and_no_classic_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Neither tool: no rewrite (spawn fails loudly on the classic name).
        assert!(!hls_needs_unified_rewrite(root));
        // Unified CLI only (Vitis 2025.1+): rewrite.
        std::fs::write(bin.join("vitis-run"), "").unwrap();
        assert!(hls_needs_unified_rewrite(root));
        // Classic binary present (<= 2024.2): keep the tested entry point.
        std::fs::write(bin.join("vitis_hls"), "").unwrap();
        assert!(!hls_needs_unified_rewrite(root));
    }

    // Exercise the installed entry point and settings script together.
    // Some CI hosts mount their temp directories with noexec.
    #[cfg(unix)]
    fn install_tool(root: &Path, program: &str, body: &str) -> bool {
        use std::process::Command;
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            root.join("settings64.sh"),
            r#"export TAPA_SETTINGS_MARKER=activated
export PATH="${BASH_SOURCE[0]%/*}/bin:$PATH"
"#,
        )
        .unwrap();
        let tool = bin.join(program);
        // Open the script for writing only in the installer. Otherwise a
        // concurrent fork can inherit the writer and block exec (ETXTBSY).
        let install = r#"printf '%s\n' '#!/bin/sh' "$1" > "$0" && chmod 755 "$0""#;
        let status = Command::new("sh")
            .args(["-c", install])
            .arg(&tool)
            .arg(body)
            .status()
            .unwrap();
        assert!(status.success());
        match Command::new(&tool).output() {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping: temp dir does not allow executing scripts");
                false
            }
            result => {
                assert!(result.unwrap().status.success());
                true
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_runner_rewrites_hls_to_vitis_run_when_classic_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Vitis");
        if !install_tool(&root, "vitis-run", r#"printf '%s' "$*""#) {
            return;
        }

        let inv = ToolInvocation::new("vitis_hls")
            .arg("-f")
            .arg("run_hls.tcl")
            .env("XILINX_HLS", "")
            .env("XILINX_VITIS", root.display().to_string());
        let out = LocalToolRunner::new().run(&inv).unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "--mode hls --tcl run_hls.tcl");
    }

    /// Bare program names must resolve via the caller's `PATH`.
    /// Without this, bare `vitis_hls` / `vivado` spawn calls fail on a
    /// configured local host because the child has no `PATH` to search.
    #[test]
    fn local_runner_inherits_parent_path_for_bare_programs() {
        let runner = LocalToolRunner::new();
        // `sh` resolves purely via PATH: if env_clear() were in
        // effect, this spawn would fail with ENOENT.
        let inv = ToolInvocation::new("sh").arg("-c").arg("printf ok");
        let out = runner
            .run(&inv)
            .expect("bare `sh` must resolve via inherited PATH");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "ok");
    }

    #[cfg(unix)]
    #[test]
    fn local_runner_resolves_overridden_path_in_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/sh", tmp.path().join("tapa-path-probe")).unwrap();
        for program in ["tapa-path-probe", "./tapa-path-probe"] {
            let mut inv = ToolInvocation::new(program)
                .arg("-c")
                .arg("printf '%s' \"$0\"")
                .env("PATH", ":/bin");
            inv.cwd = Some(crate::util::utf8(tmp.path()));
            let out = LocalToolRunner::new().run(&inv).unwrap();
            assert_eq!(out.exit_code, 0);
            assert_eq!(out.stdout, program);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_runner_activates_xilinx_settings_for_local_tools() {
        for (tool, root_env) in [
            ("vitis_hls", "XILINX_HLS"),
            ("vitis_hls", "XILINX_VITIS"),
            ("vivado", "XILINX_VIVADO"),
            ("vivado", "XILINX_VITIS"),
            ("v++", "XILINX_VITIS"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("user's Xilinx Tools");
            if !install_tool(
                &root,
                tool,
                r#"printf '%s|%s' "$TAPA_SETTINGS_MARKER" "$1""#,
            ) {
                return;
            }
            let mut inv = ToolInvocation::new(tool)
                .arg("argument with spaces")
                .env("XILINX_HLS", "")
                .env("XILINX_VITIS", "")
                .env("XILINX_VIVADO", "");
            inv.env
                .insert(root_env.to_string(), root.display().to_string().into());

            let out = LocalToolRunner::new()
                .run(&inv)
                .unwrap_or_else(|e| panic!("{root_env} did not activate {tool}: {e}"));
            assert_eq!(out.exit_code, 0, "{root_env} / {tool}");
            assert_eq!(
                out.stdout, "activated|argument with spaces",
                "{root_env} / {tool}"
            );
        }
    }

    /// Each tool takes its own installation, so one flow may mix releases:
    /// on the VCK5000, HLS and the AI Engine compiler from a newer Vitis
    /// than the 2022.2 `v++` that links the platform.
    #[test]
    fn each_tool_takes_its_own_installation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("settings64.sh"), "").unwrap();
            dir.display().to_string()
        };
        let (hls, vitis, vivado) = (root("hls"), root("vitis"), root("vivado"));
        for (tool, want) in [
            ("vitis_hls", &hls),
            ("vivado", &vivado),
            ("aiecompiler", &vitis),
            ("v++", &vitis),
        ] {
            let inv = ToolInvocation::new(tool)
                .env("XILINX_HLS", hls.as_str())
                .env("XILINX_VITIS", vitis.as_str())
                .env("XILINX_VIVADO", vivado.as_str());
            assert_eq!(
                local_xilinx_settings(&inv),
                Some(PathBuf::from(want).join("settings64.sh")),
                "{tool}"
            );
        }
    }

    #[test]
    fn local_runner_ignores_xilinx_roots_for_unrelated_tools() {
        let inv = ToolInvocation::new("sh").env("XILINX_HLS", "/definitely/missing");
        assert!(
            local_xilinx_settings(&inv).is_none(),
            "only Xilinx tool invocations should source settings64.sh"
        );
    }

    /// `ToolInvocation::env` entries must overlay (not replace) the
    /// inherited env — so a caller can set `XILINX_HLS=/opt/...` while
    /// still letting the child see `PATH`, `HOME`, etc.
    #[test]
    fn local_runner_invocation_env_overlays_parent() {
        // Guarantee the parent has a non-empty PATH to inherit; the
        // test runner always sets it, but assert explicitly.
        assert!(std::env::var_os("PATH").is_some());
        let runner = LocalToolRunner::new();
        let inv = ToolInvocation::new("/bin/sh")
            .arg("-c")
            .arg("printf '%s\n' \"$TAPA_PROBE_VAR\" && test -n \"$PATH\" && echo path-ok")
            .env("TAPA_PROBE_VAR", "from-inv");
        let out = runner.run(&inv).unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(
            out.stdout.contains("from-inv"),
            "overlay lost: {}",
            out.stdout
        );
        assert!(
            out.stdout.contains("path-ok"),
            "inherited PATH lost: {}",
            out.stdout
        );
    }

    #[test]
    fn local_runner_preserves_spaces_and_single_quotes_in_arguments() {
        for arg in ["hello world", "it's working"] {
            let inv = ToolInvocation::new("/bin/sh")
                .arg("-c")
                .arg("printf '%s' \"$1\"")
                .arg("dummy")
                .arg(arg);
            let out = LocalToolRunner::new().run(&inv).unwrap();
            assert_eq!(out.exit_code, 0);
            assert_eq!(out.stdout, arg);
        }
    }

    /// A relative typed path names a file relative to the caller, as the
    /// remote runner reads it: a tool started in another `cwd` (HLS runs in a
    /// stage tempdir) must still find a user's relative `-Iinc`.
    #[test]
    fn local_runner_resolves_relative_typed_paths_against_the_caller() {
        let caller = crate::util::utf8(std::env::current_dir().expect("cwd"));
        let file = "Cargo.toml";
        assert!(caller.join(file).is_file(), "test runs in the crate root");
        let stage = tempfile::tempdir().expect("stage");
        let mut inv = ToolInvocation::new("/bin/sh")
            .arg("-c")
            .arg("test -f \"$1\" && test -f \"${2#-I}\" && test -f \"$TAPA_FILE\"")
            .arg("dummy")
            .arg(ToolValue::path(file))
            .arg(ToolValue::prefixed_path("-I", file))
            .env("TAPA_FILE", ToolValue::path(file));
        inv.cwd = Some(crate::util::utf8(stage.path()));
        let out = LocalToolRunner::new().run(&inv).expect("run");
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    }

    /// A terminal delivers Ctrl+C to tapa's process group, so a tool must be
    /// in that group to be interrupted with tapa: in a group of its own, an
    /// hours-long `v++` link outlived the Ctrl+C that ended tapa.
    #[cfg(unix)]
    #[test]
    fn local_runner_keeps_tools_in_the_callers_process_group() {
        let inv = ToolInvocation::new("/bin/sh")
            .arg("-c")
            .arg("ps -o pgid= -p $$ -p \"$1\"")
            .arg("dummy")
            .arg(std::process::id().to_string());
        let out = LocalToolRunner::new().run(&inv).expect("run");
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let groups: Vec<&str> = out.stdout.split_whitespace().collect();
        assert_eq!(groups.len(), 2, "{}", out.stdout);
        assert_eq!(
            groups[0], groups[1],
            "the tool must share the caller's process group"
        );
    }
}
