//! SSH multiplexing helpers.
//!
//! `SshSession` runs remote vendor tools and owns the
//! full control-master lifecycle: lazy open via `ssh … true`, liveness
//! probe via `ssh -O check`, teardown via `ssh -O exit` plus on-disk
//! socket unlink, and auto-restart on transient mux classifications.

use std::process::{Command, Stdio};
use std::sync::Mutex;

use camino::Utf8PathBuf;

use crate::error::{Result, XilinxError};
use crate::runtime::config::RemoteConfig;

const TRANSIENT_PATTERNS: &[&str] = &[
    "control socket connect",
    "mux_client_hello_exchange",
    "mux_client_request_session",
    "mux_client_read_packet",
    "read from master failed",
    "master is dead",
    "stale control socket",
    "master refused session request",
    "broken pipe",
    // OpenSSH's exit code 255 indicates an SSH-level failure
    // (connection lost, mux gone, host unreachable mid-command).
    // The runner wraps those into RemoteTransfer messages carrying
    // the literal `exit 255` token; treat them as transient so the
    // in-runner retry covers cleanup-daemon / cross-session races.
    "exit 255",
];

const PERMANENT_PATTERNS: &[&str] = &[
    "permission denied",
    "too many authentication failures",
    "no supported authentication methods",
    "could not resolve hostname",
    "connection refused",
    "no route to host",
    "network is unreachable",
];

/// Authentication and host errors win even when a transfer reports the
/// generic SSH failure status (exit 255). Only a mux failure gets a retry.
#[must_use]
pub(super) fn transient_mux(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    !PERMANENT_PATTERNS.iter().any(|p| lower.contains(p))
        && TRANSIENT_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Live ControlMaster session with lazy establishment, health checks,
/// teardown, and reconnection after transient mux failures.
pub struct SshSession {
    cfg: RemoteConfig,
    ready: Mutex<bool>,
}

impl SshSession {
    pub fn new(cfg: RemoteConfig) -> Self {
        Self {
            cfg,
            ready: Mutex::new(false),
        }
    }

    pub fn config(&self) -> &RemoteConfig {
        &self.cfg
    }

    /// Directory holding control-master sockets: the user-supplied
    /// `ssh_control_dir` from `RemoteConfig` wins; otherwise
    /// `$XDG_RUNTIME_DIR/tapa/ssh` when set, else `/tmp/tapa-ssh-mux`.
    #[must_use]
    pub fn control_dir(&self) -> Utf8PathBuf {
        if let Some(dir) = self.cfg.ssh_control_dir.as_ref() {
            return dir.clone();
        }
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
            return crate::util::utf8(xdg).join("tapa").join("ssh");
        }
        Utf8PathBuf::from("/tmp/tapa-ssh-mux")
    }

    /// Build an `ssh` command with connection and multiplexing options.
    /// Inspect its ordered argument vector with [`Command::get_args`].
    pub fn base_cmd(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes"])
            .args(["-o", "StrictHostKeyChecking=accept-new"])
            .args(["-o", "ConnectTimeout=10"])
            .arg("-p")
            .arg(self.cfg.port.to_string());
        if let Some(key) = &self.cfg.key_file {
            cmd.arg("-i").arg(key);
        }
        if self.cfg.ssh_multiplex {
            let control_path = self.control_dir().join("cm-%C");
            cmd.args(["-o", "ControlMaster=auto"])
                .args(["-o", &format!("ControlPath={control_path}")])
                .args([
                    "-o",
                    &format!("ControlPersist={}", self.cfg.ssh_control_persist),
                ])
                .args(["-o", "ServerAliveInterval=30"])
                .args(["-o", "ServerAliveCountMax=3"]);
        }
        cmd
    }

    /// Build an `ssh` command that executes `remote_cmd` on the target host.
    pub fn exec_cmd(&self, remote_cmd: &str) -> Command {
        let mut cmd = self.base_cmd();
        cmd.arg(self.ssh_target()).arg(remote_cmd);
        cmd
    }

    /// Build an `ssh` control command (`-O check` / `-O exit`).
    pub fn control_cmd(&self, op: &str) -> Command {
        let mut cmd = self.base_cmd();
        cmd.args(["-O", op]).arg(self.ssh_target());
        cmd
    }

    pub fn ssh_target(&self) -> String {
        format!("{}@{}", self.cfg.user, self.cfg.host)
    }

    /// Force the next remote invocation to establish a new master.
    pub fn invalidate(&self) {
        *self.ready.lock().unwrap() = false;
    }

    /// Tear down the control master so the next [`Self::ensure_established`]
    /// creates a fresh socket.
    ///
    /// 1. Mark the current master unavailable with [`Self::invalidate`].
    /// 2. Ask OpenSSH to close the master cleanly via
    ///    `ssh -O exit <target>`. A dead or missing master produces
    ///    non-zero exit, ignored.
    /// 3. Best-effort remove every `cm-*` file under the configured
    ///    control directory — handles the case where OpenSSH left
    ///    behind a stale socket whose master process is gone.
    ///
    /// Called when an in-flight command fails
    /// with a transient mux error so the retry path observes a
    /// clean mux state.
    pub fn reset_mux(&self) {
        self.invalidate();
        if !self.cfg.ssh_multiplex {
            return;
        }
        self.run_control("exit");
        let dir = self.control_dir();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for ent in entries.flatten() {
                if ent
                    .file_name()
                    .to_str()
                    .is_some_and(|s| s.starts_with("cm-"))
                {
                    let _ = std::fs::remove_file(ent.path());
                }
            }
        }
    }

    /// Probe whether the control master is currently healthy by
    /// invoking `ssh -O check <target>`. Returns `true` when the
    /// master responds to the control command, `false` otherwise.
    /// `ensure_established()` uses it as its liveness gate.
    #[must_use]
    pub fn control_master_alive(&self) -> bool {
        self.cfg.ssh_multiplex && self.run_control("check")
    }

    fn run_control(&self, op: &str) -> bool {
        self.control_cmd(op)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Establish (or reuse) the ControlMaster socket.
    ///
    /// Return immediately when the master is ready and passes its liveness
    /// check. Otherwise run `ssh <target> true` to establish the connection.
    /// With multiplexing enabled, `ControlMaster=auto` opens or reuses the socket.
    /// A transient multiplexing failure returns [`XilinxError::SshMuxLost`].
    /// Other connection failures return [`XilinxError::SshConnect`].
    pub fn ensure_established(&self) -> Result<()> {
        {
            let ready = self.ready.lock().unwrap();
            if *ready && self.control_master_alive() {
                return Ok(());
            }
        }
        let failed = |detail| XilinxError::SshConnect {
            host: self.cfg.host.clone(),
            detail,
        };
        if self.cfg.ssh_multiplex {
            let dir = self.control_dir();
            std::fs::create_dir_all(&dir)
                .map_err(|e| failed(format!("create control dir {dir}: {e}")))?;
        }
        let out = self
            .exec_cmd("true")
            .output()
            .map_err(|e| failed(format!("spawn ssh: {e}")))?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy_owned(out.stderr);
            return Err(if transient_mux(&detail) {
                XilinxError::SshMuxLost { detail }
            } else {
                failed(detail)
            });
        }
        *self.ready.lock().unwrap() = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_mux_patterns_trigger_recovery() {
        for p in TRANSIENT_PATTERNS {
            assert!(transient_mux(p), "{p}");
            assert!(transient_mux(&format!("ssh: {p} at line 42")), "{p}");
        }
    }

    #[test]
    fn authentication_and_host_failures_override_exit_255() {
        let wrapper = "remote tar -cz failed (exit 255): ";
        assert!(transient_mux(wrapper), "unqualified exit 255");
        for message in [
            "Permission denied (publickey)",
            "ssh: Could not resolve hostname unknown",
        ] {
            assert!(!transient_mux(message), "{message}");
            assert!(!transient_mux(&format!("{wrapper}{message}")), "{message}");
        }
    }

    #[test]
    fn unknown_stderr_is_not_retried() {
        assert!(!transient_mux("something entirely different"));
    }

    fn base_cfg() -> RemoteConfig {
        RemoteConfig {
            host: "h".into(),
            user: "u".into(),
            port: 22,
            key_file: Some(Utf8PathBuf::from("/tmp/key")),
            xilinx_settings: None,
            work_dir: "/tmp/tapa-remote".into(),
            ssh_control_dir: None,
            ssh_control_persist: "30m".into(),
            ssh_multiplex: true,
        }
    }

    #[test]
    fn ssh_args_include_control_master_and_path_when_enabled() {
        let sess = SshSession::new(base_cfg());
        let cmd = sess.base_cmd();
        assert!(cmd.get_args().any(|a| a == "ControlMaster=auto"));
        assert!(cmd.get_args().any(|a| a == "/tmp/key"));
        assert!(
            cmd.get_args()
                .filter_map(|a| a.to_str())
                .any(|a| a.starts_with("ControlPath=") && a.ends_with("/cm-%C")),
            "missing ControlPath in {cmd:?}"
        );
    }

    #[test]
    fn ssh_args_use_configured_control_dir() {
        let mut cfg = base_cfg();
        cfg.ssh_control_dir = Some(Utf8PathBuf::from("/var/run/taparc"));
        let sess = SshSession::new(cfg);
        assert!(sess
            .base_cmd()
            .get_args()
            .any(|a| a == "ControlPath=/var/run/taparc/cm-%C"));
    }
}
