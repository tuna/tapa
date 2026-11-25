//! Commands that compile nothing must not create the work directory: a
//! `tapa version` or `tapa g++` run in a source tree would otherwise leave a
//! `./work.out` behind.

use std::process::{Command, Output};

fn tapa_in(cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tapa"))
        .args(args)
        .current_dir(cwd)
        .env("TAPA_NO_UPDATE_CHECK", "1")
        .env("TAPA_RC_PATH", cwd.join(".taparc"))
        .output()
        .expect("run tapa")
}

#[test]
fn commands_that_compile_nothing_leave_no_work_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(tapa_in(dir.path(), &["version"]).status.success());
    assert!(
        tapa_in(dir.path(), &["g++", "--executable", "true", "--", "-v"])
            .status
            .success()
    );
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read cwd")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(entries.is_empty(), "left behind: {entries:?}");
}

#[test]
fn chained_help_and_parse_errors_precede_compiler_setup() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(".taparc"), "[").expect("write malformed config");
    let analyze = ["analyze", "--top", "Top", "-f", "missing.cpp"];

    let help = tapa_in(dir.path(), &[&analyze[..], &["synth", "--help"]].concat());
    assert!(help.status.success(), "{help:?}");
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: tapa synth"));

    let error = tapa_in(dir.path(), &[&analyze[..], &["unknown-step"]].concat());
    assert!(!error.status.success());
    assert!(
        String::from_utf8_lossy(&error.stderr).contains("unknown-step"),
        "{error:?}"
    );
    assert!(!dir.path().join("work.out").exists());
}
