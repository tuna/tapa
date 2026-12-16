//! Tests for the remote-config bootstrap.
//!
//! Loaded from `remote_config.rs` via `#[path = "remote_config/tests.rs"] mod tests`
//! so the per-file LOC budget on `remote_config.rs` stays under 450.

use super::*;
use camino::Utf8Path;
use clap::Parser;
use std::sync::{Mutex, MutexGuard};

// Bootstrap mutates process-wide env (TAPA_RC_PATH, HOME, XILINX_*),
// so all tests in this module must serialize.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn globals(flags: &[&str]) -> GlobalArgs {
    GlobalArgs::try_parse_from(std::iter::once("tapa").chain(flags.iter().copied()))
        .expect("parse global options")
}

fn write_taparc(td: &tempfile::TempDir, body: &str) -> PathBuf {
    let p = td.path().join(".taparc");
    std::fs::write(&p, body).expect("write taparc");
    p
}

#[track_caller]
fn assert_error_path(err: &CliError, path: &Path, what: &str) {
    let msg = err.to_string();
    assert!(
        msg.contains(&path.display().to_string()),
        "error must name the {what}: {msg}"
    );
}

/// Scoped guard that sets env vars on construction and clears them
/// (or restores the prior value) on drop. Avoids cross-test leakage.
struct EnvGuard {
    keys: Vec<(&'static str, Option<std::ffi::OsString>)>,
    dir: tempfile::TempDir,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn new() -> Self {
        Self {
            _lock: ENV_LOCK.lock().unwrap(),
            keys: Vec::new(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn set(&mut self, k: &'static str, v: &str) {
        self.keys.push((k, std::env::var_os(k)));
        std::env::set_var(k, v);
    }

    fn taparc(&mut self, body: &str) -> PathBuf {
        let p = write_taparc(&self.dir, body);
        self.set(TAPARC_PATH_ENV, p.to_str().unwrap());
        p
    }

    fn missing_taparc(&mut self) {
        let p = self.dir.path().join(".taparc-missing");
        self.set(TAPARC_PATH_ENV, p.to_str().unwrap());
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.keys.drain(..).rev() {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
fn missing_taparc_and_no_cli_returns_none() {
    let mut env = EnvGuard::new();
    env.missing_taparc();
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(cfg.is_none(), "no taparc + no --remote-host => None");
}

#[test]
fn taparc_without_host_returns_none() {
    let mut env = EnvGuard::new();
    env.taparc("remote:\n  user: alice\n");
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(
        cfg.is_none(),
        "taparc without `host` must yield None to match current",
    );
}

#[test]
fn taparc_with_no_remote_section_returns_none() {
    let mut env = EnvGuard::new();
    env.taparc("unrelated: yes\n");
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(cfg.is_none(), "no [remote] section => None");
}

#[test]
fn taparc_defaults_flow_through() {
    let mut env = EnvGuard::new();
    env.set("HOME", "/home/alice");
    env.taparc(
        "remote:\n  host: fpga01.example.com\n  user: alice\n  port: 2222\n  \
         key_file: ~/.ssh/id_ed25519\n  \
         xilinx_settings: /opt/xilinx/settings64.sh\n",
    );
    let cfg = build_remote_config(&globals(&[]))
        .unwrap()
        .expect("config must be Some when taparc has host");
    assert_eq!(cfg.host, "fpga01.example.com");
    assert_eq!(cfg.user, "alice");
    assert_eq!(cfg.port, 2222);
    assert_eq!(
        cfg.key_file.as_deref(),
        Some(Utf8Path::new("/home/alice/.ssh/id_ed25519")),
        "key_file must be tilde-expanded by RemoteConfig::from_yaml_value",
    );
    assert_eq!(
        cfg.xilinx_settings.as_deref(),
        Some("/opt/xilinx/settings64.sh"),
    );
    assert!(cfg.ssh_multiplex, "default ssh_multiplex must be true");
}

#[test]
fn cli_remote_host_overrides_taparc() {
    let mut env = EnvGuard::new();
    env.set("HOME", "/home/alice");
    let p = env.taparc("remote:\n  host: from-file.example.com\n  user: file-user\n  port: 22\n");
    let args = globals(&["--remote-host=cli-user@cli-host.example.com:2200"]);
    let cfg = build_remote_config(&args).unwrap().unwrap();
    assert_eq!(cfg.host, "cli-host.example.com");
    assert_eq!(cfg.user, "cli-user");
    assert_eq!(cfg.port, 2200);

    // Host overrides precede field validation, including invalid file values.
    std::fs::write(&p, "remote:\n  host: []\n  user: null\n  port: invalid\n").unwrap();
    assert_eq!(build_remote_config(&args).unwrap().unwrap(), cfg);
}

#[test]
fn cli_remote_host_without_taparc_constructs_fresh_config() {
    let mut env = EnvGuard::new();
    env.set("USER", "ci");
    env.set(TAPARC_PATH_ENV, "/path/that/cannot/exist/.taparc");
    let args = globals(&["--remote-host=fpga.example.com"]);
    let cfg = build_remote_config(&args).unwrap().unwrap();
    assert_eq!(cfg.host, "fpga.example.com");
    // No user/port in the CLI spec => fall back to defaults.
    assert_eq!(cfg.port, 22);
    assert_eq!(cfg.user, "ci");
}

#[test]
fn cli_overrides_take_precedence_for_individual_flags() {
    let mut env = EnvGuard::new();
    env.set("HOME", "/home/alice");
    env.taparc(
        "remote:\n  host: h\n  user: u\n  \
         key_file: /from/file/key\n  \
         xilinx_settings: /from/file/settings.sh\n  \
         ssh_control_dir: /from/file/ctl\n  \
         ssh_control_persist: 4h\n  \
         ssh_multiplex: true\n",
    );
    let args = globals(&[
        "--remote-key-file=~/cli-key",
        "--remote-xilinx-settings=/from/cli/settings.sh",
        "--remote-ssh-control-dir=~/cli-ctl",
        "--remote-ssh-control-persist=15m",
        "--remote-disable-ssh-mux",
    ]);
    let cfg = build_remote_config(&args).unwrap().unwrap();
    assert_eq!(
        cfg.key_file.as_deref(),
        Some(Utf8Path::new("/home/alice/cli-key")),
        "CLI --remote-key-file must override and tilde-expand",
    );
    assert_eq!(
        cfg.xilinx_settings.as_deref(),
        Some("/from/cli/settings.sh"),
        "CLI --remote-xilinx-settings must override the file value",
    );
    assert_eq!(
        cfg.ssh_control_dir.as_deref(),
        Some(Utf8Path::new("/home/alice/cli-ctl")),
    );
    assert_eq!(cfg.ssh_control_persist, "15m");
    assert!(
        !cfg.ssh_multiplex,
        "--remote-disable-ssh-mux must clobber file ssh_multiplex=true",
    );
}

#[test]
fn parse_remote_host_spec_variants() {
    let only_host = parse_remote_host_spec("h.example").unwrap();
    assert_eq!(only_host.host, "h.example");
    assert_eq!(only_host.user, None);
    assert_eq!(only_host.port, None);

    let with_port = parse_remote_host_spec("h.example:2222").unwrap();
    assert_eq!(with_port.host, "h.example");
    assert_eq!(with_port.port, Some(2222));

    let full = parse_remote_host_spec("alice@h.example:2222").unwrap();
    assert_eq!(full.user, Some("alice"));
    assert_eq!(full.host, "h.example");
    assert_eq!(full.port, Some(2222));

    let bad_port = parse_remote_host_spec("h:notaport").expect_err("bad port must fail");
    assert!(
        bad_port.contains("invalid port"),
        "error must point at port: `{bad_port}`",
    );
}

#[test]
fn malformed_taparc_errors_with_path() {
    let mut env = EnvGuard::new();
    let p = env.taparc("remote: : :\nkey: [unterminated\n");
    let err = build_remote_config(&globals(&[]))
        .expect_err("malformed taparc must error, never be silently dropped");
    assert!(
        matches!(err, CliError::RemoteConfigParse { .. }),
        "malformed taparc must surface as RemoteConfigParse: {err:?}",
    );
    assert_error_path(&err, &p, "file");
}

#[test]
fn cli_does_not_read_remote_env_vars() {
    let mut env = EnvGuard::new();
    env.set("REMOTE_HOST", "env-host.example.com");
    env.set("REMOTE_USER", "env-user");
    env.missing_taparc();
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(
        cfg.is_none(),
        "CLI assembly must not consume REMOTE_* env vars"
    );
}

#[test]
fn taparc_explicit_values_override_defaults() {
    let mut env = EnvGuard::new();
    env.set("HOME", "/home/alice");
    env.taparc("remote:\n  host: h\n  user: u\n  port: 2222\n  work_dir: /custom/work\n");
    let cfg = build_remote_config(&globals(&[])).unwrap().unwrap();
    assert_eq!(cfg.host, "h");
    assert_eq!(cfg.user, "u");
    assert_eq!(cfg.port, 2222);
    assert_eq!(cfg.work_dir, "/custom/work");
    assert_eq!(cfg.ssh_control_persist, "30m");
    assert!(cfg.ssh_multiplex);
}

#[test]
fn precedence_taparc_then_cli_overrides() {
    let mut env = EnvGuard::new();
    env.set("HOME", "/home/alice");
    env.taparc(
        "remote:\n  host: file-host\n  user: file-user\n  port: 2222\n  \
         key_file: /file/key\n  \
         xilinx_settings: /file/settings.sh\n  \
         ssh_control_dir: /file/ctl\n  \
         ssh_control_persist: 1h\n  \
         ssh_multiplex: true\n",
    );
    let args = globals(&[
        "--remote-host=cli-user@cli-host:3333",
        "--remote-key-file=/cli/key",
        "--remote-xilinx-settings=/cli/settings.sh",
        "--remote-ssh-control-dir=/cli/ctl",
        "--remote-ssh-control-persist=5m",
        "--remote-disable-ssh-mux",
    ]);
    let cfg = build_remote_config(&args).unwrap().unwrap();
    assert_eq!(cfg.host, "cli-host");
    assert_eq!(cfg.user, "cli-user");
    assert_eq!(cfg.port, 3333);
    assert_eq!(cfg.key_file.as_deref(), Some(Utf8Path::new("/cli/key")));
    assert_eq!(cfg.xilinx_settings.as_deref(), Some("/cli/settings.sh"));
    assert_eq!(
        cfg.ssh_control_dir.as_deref(),
        Some(Utf8Path::new("/cli/ctl"))
    );
    assert_eq!(cfg.ssh_control_persist, "5m");
    assert!(!cfg.ssh_multiplex);
}

#[test]
fn unreadable_taparc_errors_with_path() {
    let td = tempfile::tempdir().unwrap();
    let err = load_taparc_remote_section(td.path())
        .expect_err("a directory cannot be read as a taparc file");
    assert_error_path(&err, td.path(), "unreadable path");
}

#[test]
fn malformed_remote_section_errors_with_path() {
    let td = tempfile::tempdir().unwrap();
    let p = write_taparc(&td, "remote: not-a-mapping\n");
    let err = load_taparc_remote_section(&p).expect_err("remote must be a mapping");
    assert_error_path(&err, &p, "file");
}

#[test]
fn invalid_remote_fields_error_with_taparc_path() {
    let mut env = EnvGuard::new();
    let p = env.taparc("remote:\n  host: example.com\n  port: invalid\n");
    let err = build_remote_config(&globals(&[])).expect_err("invalid port type must error");
    assert_error_path(&err, &p, "source file, not `<merged>`");
}
