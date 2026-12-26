//! Exercise the CLI configuration loader in an isolated environment.

use super::*;
use camino::Utf8Path;
use clap::Parser;

fn globals(flags: &[&str]) -> GlobalArgs {
    GlobalArgs::try_parse_from(std::iter::once("tapa").chain(flags.iter().copied()))
        .expect("parse global options")
}

fn write_taparc(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write taparc");
}

#[track_caller]
fn assert_error_path(err: &CliError, path: &Path, what: &str) {
    let msg = err.to_string();
    assert!(
        msg.contains(&path.display().to_string()),
        "error must name the {what}: {msg}"
    );
}

// The loader, path expansion and login defaults read the real environment.
// Run each case with its own file and environment. The marker verifies that
// the exact filter ran the case, even if the module is renamed.
fn isolated(name: &str, check: fn(&Path), env: &[(&str, &str)]) {
    const CHILD: &str = "TAPA_TEST_CONFIG_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = PathBuf::from(dir);
        check(&dir.join("config.yml"));
        std::fs::File::create_new(dir.join("done")).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!("remote_config::tests::{name}"))
        .env(CHILD, dir.path())
        .env(TAPARC_PATH_ENV, dir.path().join("config.yml"))
        .env("HOME", "/home/alice")
        .env("USER", "ci")
        .env_remove("REMOTE_HOST")
        .env_remove("REMOTE_USER")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        child.status.success() && dir.path().join("done").is_file(),
        "{child:?}"
    );
}

macro_rules! config_test {
    ($name:ident, $check:expr $(, $var:expr)* $(,)?) => {
        #[test]
        fn $name() {
            isolated(stringify!($name), $check, &[$($var),*]);
        }
    };
}

config_test!(missing_taparc_and_no_cli_returns_none, |_| {
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(cfg.is_none(), "no taparc + no --remote-host => None");
});

config_test!(taparc_without_host_returns_none, |path| {
    write_taparc(path, "remote:\n  user: alice\n");
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(
        cfg.is_none(),
        "taparc without `host` must yield None to match current",
    );
});

config_test!(taparc_with_no_remote_section_returns_none, |path| {
    write_taparc(path, "unrelated: yes\n");
    let cfg = build_remote_config(&globals(&[])).unwrap();
    assert!(cfg.is_none(), "no [remote] section => None");
});

config_test!(taparc_defaults_flow_through, |path| {
    write_taparc(
        path,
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
});

config_test!(cli_remote_host_overrides_taparc, |path| {
    write_taparc(
        path,
        "remote:\n  host: from-file.example.com\n  user: file-user\n  port: 22\n",
    );
    let args = globals(&["--remote-host=cli-user@cli-host.example.com:2200"]);
    let cfg = build_remote_config(&args).unwrap().unwrap();
    assert_eq!(cfg.host, "cli-host.example.com");
    assert_eq!(cfg.user, "cli-user");
    assert_eq!(cfg.port, 2200);

    // Host overrides precede field validation, including invalid file values.
    std::fs::write(path, "remote:\n  host: []\n  user: null\n  port: invalid\n").unwrap();
    assert_eq!(build_remote_config(&args).unwrap().unwrap(), cfg);
});

config_test!(
    cli_remote_host_without_taparc_constructs_fresh_config,
    |_| {
        let args = globals(&["--remote-host=fpga.example.com"]);
        let cfg = build_remote_config(&args).unwrap().unwrap();
        assert_eq!(cfg.host, "fpga.example.com");
        // No user/port in the CLI spec => fall back to defaults.
        assert_eq!(cfg.port, 22);
        assert_eq!(cfg.user, "ci");
    }
);

config_test!(cli_overrides_take_precedence_for_individual_flags, |path| {
    write_taparc(
        path,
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
});

#[test]
fn parse_remote_host_spec_variants() {
    let parse = |spec| remote_section(None, Some(spec));
    let only_host = parse("h.example").unwrap();
    assert_eq!(only_host["host"], "h.example");
    assert!(!only_host.contains_key("user"));
    assert!(!only_host.contains_key("port"));

    let with_port = parse("h.example:2222").unwrap();
    assert_eq!(with_port["host"], "h.example");
    assert_eq!(with_port["port"], 2222);

    let full = parse("alice@h.example:2222").unwrap();
    assert_eq!(full["user"], "alice");
    assert_eq!(full["host"], "h.example");
    assert_eq!(full["port"], 2222);

    let bad_port = parse("h:notaport").expect_err("bad port must fail");
    assert!(
        matches!(&bad_port, CliError::InvalidArg(msg) if msg.contains("invalid port")),
        "error must point at port: `{bad_port}`",
    );
}

config_test!(malformed_taparc_errors_with_path, |path| {
    write_taparc(path, "remote: : :\nkey: [unterminated\n");
    let err = build_remote_config(&globals(&[]))
        .expect_err("malformed taparc must error, never be silently dropped");
    assert!(
        matches!(err, CliError::RemoteConfigParse { .. }),
        "malformed taparc must surface as RemoteConfigParse: {err:?}",
    );
    assert_error_path(&err, path, "file");
});

config_test!(
    cli_does_not_read_remote_env_vars,
    |_| {
        let cfg = build_remote_config(&globals(&[])).unwrap();
        assert!(
            cfg.is_none(),
            "CLI assembly must not consume REMOTE_* env vars"
        );
    },
    ("REMOTE_HOST", "env-host.example.com"),
    ("REMOTE_USER", "env-user")
);

config_test!(taparc_explicit_values_override_defaults, |path| {
    write_taparc(
        path,
        "remote:\n  host: h\n  user: u\n  port: 2222\n  work_dir: /custom/work\n",
    );
    let cfg = build_remote_config(&globals(&[])).unwrap().unwrap();
    assert_eq!(cfg.host, "h");
    assert_eq!(cfg.user, "u");
    assert_eq!(cfg.port, 2222);
    assert_eq!(cfg.work_dir, "/custom/work");
    assert_eq!(cfg.ssh_control_persist, "30m");
    assert!(cfg.ssh_multiplex);
});

config_test!(precedence_taparc_then_cli_overrides, |path| {
    write_taparc(
        path,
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
});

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
    let p = td.path().join(".taparc");
    write_taparc(&p, "remote: not-a-mapping\n");
    let err = load_taparc_remote_section(&p).expect_err("remote must be a mapping");
    assert_error_path(&err, &p, "file");
}

config_test!(invalid_remote_fields_error_with_taparc_path, |path| {
    write_taparc(path, "remote:\n  host: example.com\n  port: invalid\n");
    let err = build_remote_config(&globals(&[])).expect_err("invalid port type must error");
    assert_error_path(&err, path, "source file, not `<merged>`");
});
