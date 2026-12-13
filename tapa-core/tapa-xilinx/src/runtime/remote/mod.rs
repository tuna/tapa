//! Remote tool runner: tar-pipe uploads / downloads and remote
//! invocation through a shared `SshSession`.
//!
//! Each `RemoteToolRunner::run` call opens a per-invocation
//! `<work_dir>/<session_id>` directory on the remote, mirrors the
//! caller's `cwd` + uploads under `rootfs/`, relocates explicitly typed local paths
//! in command args and environment values to their
//! session-scoped remote equivalent, executes the tool with the
//! remote working directory pointed at the rewritten `cwd`, then
//! tar-pipes each requested download path back from its rootfs
//! counterpart. On a transient mux failure `run_with_mux_retry`
//! tears the master down, re-establishes the control socket, and
//! retries the in-flight command once. Each attempt owns a cleanup guard,
//! including when upload, execution, or download fails. Cleanup is best-effort
//! and never replaces the original error.

mod transport;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};

use self::transport::{cleanup_session, local_to_remote_path, unique_session_id, upload_batch};
pub(crate) use self::transport::{download_path, shell_quote};
use crate::error::{Result, XilinxError};
use crate::runtime::process::{
    unified_hls_args, xilinx_tool_name, ToolInvocation, ToolOutput, ToolRunner,
};
use crate::runtime::ssh::{classify_ssh_error, SshErrorKind, SshSession};

pub struct RemoteToolRunner {
    session: Arc<SshSession>,
}

struct SessionCleanup<'a> {
    session: &'a SshSession,
    directory: &'a str,
}

impl Drop for SessionCleanup<'_> {
    fn drop(&mut self) {
        cleanup_session(self.session, self.directory);
    }
}

/// The status OpenSSH exits with for a failure of its own; any other status
/// is the remote command's.
const SSH_FAILURE_EXIT: i32 = 255;

/// Environment variables forwarded to the remote. Anything else is
/// dropped unless the key begins with `TAPA_`.
const REMOTE_ENV_ALLOWLIST: &[&str] = &["HOME", "LANG", "LC_ALL", "LC_CTYPE"];

fn is_forwardable_env(key: &str) -> bool {
    REMOTE_ENV_ALLOWLIST.contains(&key) || key.starts_with("TAPA_")
}

/// One tool invocation projected into its session's rootfs. Each remote
/// output carries the original local path requested by the caller.
struct RemoteInvocation<'a> {
    uploads: Vec<Utf8PathBuf>,
    script: String,
    downloads: Vec<(&'a Utf8Path, String)>,
}

fn prepare_remote<'a>(
    inv: &'a ToolInvocation,
    session_dir: &str,
    xilinx_settings: Option<&str>,
) -> RemoteInvocation<'a> {
    // Relative paths, including the default work directory, are relative to
    // the caller. Upload the work tree first, then each existing extra once.
    let cwd = inv.cwd.as_ref().map(crate::util::absolutize);
    let remote_cwd = match &cwd {
        Some(cwd) => local_to_remote_path(cwd, session_dir),
        None => format!("{session_dir}/rootfs"),
    };
    let mut seen = std::collections::HashSet::new();
    let uploads = cwd
        .into_iter()
        .chain(inv.uploads.iter().map(crate::util::absolutize))
        .filter(|p| p.exists() && seen.insert(p.clone()))
        .collect();
    let relocate =
        |path: &Utf8Path| local_to_remote_path(&crate::util::absolutize(path), session_dir);
    let mut parts = Vec::new();
    let mut downloads = Vec::with_capacity(inv.downloads.len());
    for dl in &inv.downloads {
        let remote_dl = relocate(dl);
        let remote_parent = Path::new(&remote_dl)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("/");
        parts.push(format!("mkdir -p {}", shell_quote(remote_parent)));
        downloads.push((dl.as_path(), remote_dl));
    }
    if let Some(xs) = xilinx_settings.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("source {}", shell_quote(xs)));
    }
    for (k, v) in &inv.env {
        if !is_forwardable_env(k) {
            continue;
        }
        let rv = v.render(relocate);
        parts.push(format!("export {}={}", k, shell_quote(&rv)));
    }
    let rewritten_args: Vec<String> = inv.args.iter().map(|a| a.render(relocate)).collect();
    let command = |program: &str, args: &[String]| {
        std::iter::once(shell_quote(program))
            .chain(args.iter().map(|a| shell_quote(a)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let exec = command(&inv.program, &rewritten_args);
    if xilinx_tool_name(&inv.program) == "vitis_hls" {
        // Vitis 2025.1+ removed the classic `vitis_hls` executable in
        // favor of the unified `vitis-run` CLI. Which form applies is a
        // property of the remote installation, so decide in the remote
        // shell (after its settings script populated PATH).
        let unified_exec = command("vitis-run", &unified_hls_args(&rewritten_args));
        parts.push(format!(
            "cd {} && if ! command -v vitis_hls >/dev/null 2>&1 \
                && command -v vitis-run >/dev/null 2>&1; \
                then exec {}; else exec {}; fi",
            shell_quote(&remote_cwd),
            unified_exec,
            exec
        ));
    } else {
        parts.push(format!("cd {} && exec {}", shell_quote(&remote_cwd), exec));
    }
    RemoteInvocation {
        uploads,
        script: format!("bash -c {}", shell_quote(&parts.join(" ; "))),
        downloads,
    }
}

impl RemoteToolRunner {
    pub fn new(session: Arc<SshSession>) -> Self {
        Self { session }
    }

    /// Each attempt owns its staging directory until collection finishes.
    fn run_once(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
        self.session.ensure_established()?;
        let config = self.session.config();
        let directory = format!("{}/{}", config.work_dir, unique_session_id());
        let plan = prepare_remote(inv, &directory, config.xilinx_settings.as_deref());
        let _cleanup = SessionCleanup {
            session: &self.session,
            directory: &directory,
        };
        upload_batch(&self.session, &directory, &plan.uploads)?;
        self.exec_and_collect(&plan)
    }

    fn exec_and_collect(&self, plan: &RemoteInvocation<'_>) -> Result<ToolOutput> {
        let mut ssh = self.session.exec_cmd(&plan.script);
        ssh.stdout(Stdio::piped());
        ssh.stderr(Stdio::piped());
        let child = ssh.spawn().map_err(|e| {
            XilinxError::RemoteTransfer(format!("cannot spawn ssh to run a remote command: {e}"))
        })?;
        let out = child.wait_with_output().map_err(|e| {
            XilinxError::RemoteTransfer(format!("cannot wait for the ssh command: {e}"))
        })?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let code = out.status.code().unwrap_or(-1);
        // ssh forwards the remote command's own exit status and stderr, and
        // exits 255 only for its own failures. A tool that fails with "Broken
        // pipe" in its log is a tool failure, not a lost connection to retry.
        if code == SSH_FAILURE_EXIT
            && !stderr.is_empty()
            && classify_ssh_error(&stderr) == SshErrorKind::TransientMux
        {
            self.session.invalidate();
            return Err(XilinxError::SshMuxLost { detail: stderr });
        }

        // Download artifacts regardless of exit code so that failure logs
        // and `--keep-hls-work-dir` project trees are preserved locally. A
        // failed tool usually leaves some requested output unwritten; that
        // download failure must not replace the tool's own exit code and
        // diagnostics, so after a failure each download is best-effort.
        for (raw, remote_src) in &plan.downloads {
            match download_path(&self.session, remote_src, raw.as_std_path()) {
                Ok(()) => {}
                Err(error) if code != 0 => {
                    log::warn!("cannot download `{raw}` after the remote tool failed: {error}");
                }
                Err(error) => return Err(error),
            }
        }

        Ok(ToolOutput {
            exit_code: code,
            stdout,
            stderr,
        })
    }
}

/// Pure mux-retry driver. Takes two callbacks — the attempt and the
/// recovery — so the retry branch is unit-testable without a live
/// `SshSession`. `attempt` is invoked once; if it returns a
/// recoverable mux error (per [`is_recoverable_mux_error`]) the
/// caller runs `recover` (typically `reset_mux` + `ensure_established`)
/// and then retries `attempt` exactly once. Non-recoverable errors pass
/// through unchanged.
fn run_with_mux_retry<A, R>(mut attempt: A, mut recover: R) -> Result<ToolOutput>
where
    A: FnMut() -> Result<ToolOutput>,
    R: FnMut() -> Result<()>,
{
    match attempt() {
        Ok(out) => Ok(out),
        Err(err) if is_recoverable_mux_error(&err) => {
            recover()?;
            attempt()
        }
        Err(e) => Err(e),
    }
}

impl ToolRunner for RemoteToolRunner {
    fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
        run_with_mux_retry(
            || self.run_once(inv),
            || {
                self.session.reset_mux();
                self.session.ensure_established()
            },
        )
    }
}

fn is_recoverable_mux_error(err: &XilinxError) -> bool {
    match err {
        XilinxError::SshMuxLost { .. } => true,
        XilinxError::RemoteTransfer(msg) => classify_ssh_error(msg) == SshErrorKind::TransientMux,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for `run_with_mux_retry` and `prepare_remote` run locally.
    //! Integration tests that drive a real `RemoteToolRunner` live
    //! under `tests/integration_remote.rs`.

    use super::*;
    use crate::runtime::process::ToolOutput;
    use crate::ToolValue;
    use std::cell::Cell;

    #[test]
    fn mux_retry_recovers_then_returns_success() {
        let call_count = Cell::new(0u32);
        let recover_count = Cell::new(0u32);
        let out = run_with_mux_retry(
            || {
                let n = call_count.get();
                call_count.set(n + 1);
                if n == 0 {
                    Err(XilinxError::SshMuxLost {
                        detail: "mux_client_read_packet: broken pipe".into(),
                    })
                } else {
                    Ok(ToolOutput {
                        exit_code: 0,
                        stdout: "post-retry-ok".into(),
                        stderr: String::new(),
                    })
                }
            },
            || {
                recover_count.set(recover_count.get() + 1);
                Ok(())
            },
        )
        .expect("retry must surface the second attempt's Ok");
        assert_eq!(out.stdout, "post-retry-ok");
        assert_eq!(call_count.get(), 2);
        assert_eq!(recover_count.get(), 1);
    }

    #[test]
    fn mux_retry_non_recoverable_err_propagates_without_retry() {
        let call_count = Cell::new(0u32);
        let recover_count = Cell::new(0u32);
        let err = run_with_mux_retry(
            || {
                call_count.set(call_count.get() + 1);
                Err(XilinxError::ToolFailure {
                    program: "vivado".into(),
                    code: 1,
                    stderr: "license error".into(),
                })
            },
            || {
                recover_count.set(recover_count.get() + 1);
                Ok(())
            },
        )
        .expect_err("non-recoverable error must propagate");
        assert!(matches!(err, XilinxError::ToolFailure { .. }));
        assert_eq!(call_count.get(), 1);
        assert_eq!(recover_count.get(), 0);
    }

    #[test]
    fn mux_retry_transfer_stage_transient_remote_transfer_recovers() {
        let call_count = Cell::new(0u32);
        let out = run_with_mux_retry(
            || {
                let n = call_count.get();
                call_count.set(n + 1);
                if n == 0 {
                    Err(XilinxError::RemoteTransfer(
                        "remote tar -cz failed: mux_client_read_packet: read from master failed: Broken pipe"
                            .into(),
                    ))
                } else {
                    Ok(ToolOutput {
                        exit_code: 0,
                        stdout: "download-ok".into(),
                        stderr: String::new(),
                    })
                }
            },
            || Ok(()),
        )
        .expect("transfer-stage transient must retry");
        assert_eq!(out.stdout, "download-ok");
        assert_eq!(call_count.get(), 2);
    }

    #[test]
    fn mux_retry_second_attempt_err_propagates() {
        let call_count = Cell::new(0u32);
        let err = run_with_mux_retry(
            || {
                let n = call_count.get();
                call_count.set(n + 1);
                if n == 0 {
                    Err(XilinxError::SshMuxLost {
                        detail: "broken pipe".into(),
                    })
                } else {
                    Err(XilinxError::ToolFailure {
                        program: "vivado".into(),
                        code: 2,
                        stderr: "real failure".into(),
                    })
                }
            },
            || Ok(()),
        )
        .expect_err("second attempt err must propagate");
        assert!(matches!(err, XilinxError::ToolFailure { code: 2, .. }));
        assert_eq!(call_count.get(), 2);
    }

    #[test]
    fn build_script_splices_downloads_settings_env_and_exec() {
        // Representative full invocation: one download-parent mkdir,
        // the Xilinx settings source line, one allowlisted env entry
        // whose value is rewritten (with a non-allowlisted entry
        // dropped), and absolute paths rewritten in the args before
        // the `cd && exec` line.
        let mut inv = ToolInvocation::new("vitis_hls")
            .arg("-f")
            .arg(ToolValue::path("/work/top/run.tcl"))
            .env("TAPA_TCL", ToolValue::path("/work/top/run.tcl"))
            .env("AWS_SECRET_KEY", "s3cr3t");
        inv.cwd = Some("/work/top".into());
        inv.downloads.push("/work/top/work.out".into());
        let script = prepare_remote(
            &inv,
            "/tmp/tapa-remote/tapa-1-2-3",
            Some("/opt/Xilinx/Vitis/2023.2/settings64.sh"),
        )
        .script;
        assert_eq!(
            script,
            "bash -c 'mkdir -p /tmp/tapa-remote/tapa-1-2-3/rootfs/work/top ; \
                source /opt/Xilinx/Vitis/2023.2/settings64.sh ; \
                export TAPA_TCL=/tmp/tapa-remote/tapa-1-2-3/rootfs/work/top/run.tcl ; \
                cd /tmp/tapa-remote/tapa-1-2-3/rootfs/work/top && \
                if ! command -v vitis_hls >/dev/null 2>&1 && \
                command -v vitis-run >/dev/null 2>&1; \
                then exec vitis-run --mode hls --tcl \
                /tmp/tapa-remote/tapa-1-2-3/rootfs/work/top/run.tcl; \
                else exec vitis_hls -f \
                /tmp/tapa-remote/tapa-1-2-3/rootfs/work/top/run.tcl; fi'"
        );
    }

    #[test]
    fn build_script_relocates_only_explicit_paths() {
        let mut inv = ToolInvocation::new("vivado")
            .arg("-source")
            .arg(ToolValue::path("/opt/a/b/run.tcl"))
            .arg(ToolValue::prefixed_path("-log=", "/opt/a/vivado.log"))
            .arg("-DROOT=/opt/a/b")
            .env(
                "TAPA_CFLAGS",
                ToolValue::join(
                    [
                        ToolValue::prefixed_path("-I", "/opt/a"),
                        "-DROOT=/opt/a".into(),
                    ],
                    " ",
                ),
            );
        inv.cwd = Some("/opt/a".into());
        let script = prepare_remote(&inv, "/tmp/tapa-remote/tapa-9-9-9", None).script;
        let full_cmd =
            "export TAPA_CFLAGS='-I/tmp/tapa-remote/tapa-9-9-9/rootfs/opt/a -DROOT=/opt/a' ; \
            cd /tmp/tapa-remote/tapa-9-9-9/rootfs/opt/a && \
            exec vivado -source /tmp/tapa-remote/tapa-9-9-9/rootfs/opt/a/b/run.tcl \
            '-log=/tmp/tapa-remote/tapa-9-9-9/rootfs/opt/a/vivado.log' '-DROOT=/opt/a/b'";
        assert_eq!(script, format!("bash -c {}", shell_quote(full_cmd)));
    }

    #[test]
    fn build_script_quotes_words_containing_spaces() {
        // A cwd / rewritten arg with a space is single-quoted at its
        // point of use. The outer `bash -c` wrap re-quotes the
        // assembled script via `shell_quote` (pinned separately in
        // `transport`), so this test pins the assembled script text.
        let mut inv = ToolInvocation::new("v++")
            .arg("--kernel")
            .arg(ToolValue::path("/proj/hello world/kernel.cpp"))
            .arg("--output")
            .arg("my kernel.xo");
        inv.cwd = Some("/proj/hello world".into());
        let script = prepare_remote(&inv, "/tmp/tapa-remote/tapa-7-7-7", None).script;
        let full_cmd = "cd '/tmp/tapa-remote/tapa-7-7-7/rootfs/proj/hello world' \
            && exec v++ --kernel '/tmp/tapa-remote/tapa-7-7-7/rootfs/proj/hello world/kernel.cpp' \
            --output 'my kernel.xo'";
        assert_eq!(script, format!("bash -c {}", shell_quote(full_cmd)));
    }

    #[test]
    fn build_script_without_cwd_uses_rootfs_and_skips_blank_settings() {
        // No cwd -> the remote cwd falls back to the session's
        // `rootfs/`; a whitespace-only `xilinx_settings` contributes
        // no source line and empty download/env lists add no parts.
        let inv = ToolInvocation::new("echo").arg("hello");
        let script = prepare_remote(&inv, "/tmp/tapa-remote/tapa-5-5-5", Some("  ")).script;
        assert_eq!(
            script,
            "bash -c 'cd /tmp/tapa-remote/tapa-5-5-5/rootfs && exec echo hello'"
        );
    }
}
