//! CLI behavior across invocations in the same work directory.

use std::process::{Command, Output};

fn tapa_in(cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tapa"))
        .args(args)
        .current_dir(cwd)
        .env("TAPA_NO_UPDATE_CHECK", "1")
        .env("TAPA_CLI_SEARCH_ANCHOR", cwd)
        .env("TAPA_RC_PATH", cwd.join(".taparc"))
        .output()
        .expect("run tapa")
}

#[cfg(target_os = "linux")]
#[test]
fn source_tree_headers_leave_the_c_library_after_cxx_wrappers() {
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("tapa-lib");
    std::fs::create_dir(&lib).unwrap();
    std::os::unix::fs::symlink("/usr/include", lib.join("extra-runtime-include")).unwrap();
    let header = "#include <cstdlib>\nconstexpr int from_tree = 1;\n";
    let source = "#include <tapa.h>\nint f() { return std::abs(-from_tree); }\n";
    std::fs::write(lib.join("tapa.h"), header).unwrap();
    std::fs::write(dir.path().join("test.cpp"), source).unwrap();

    let out = tapa_in(dir.path(), &["g++", "--", "-fsyntax-only", "test.cpp"]);
    assert!(out.status.success(), "{out:?}");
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

#[cfg(unix)]
#[test]
fn analyze_writes_state_and_tapacc_artifact() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tapa_cli::{error::CliError, state::work};

    // The CLI caches its search anchor. Keep the fake compiler and its
    // anchor local to each invocation, including the --version probe.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let compiler = root.join("tapacc/tapacc");
    fs::create_dir(root.join("tapacc")).unwrap();
    let graph = r#"{
        "schema_version": 4, "target": "xilinx-hls", "top": "VecAdd",
        "tasks": {
            "VecAdd": {
                "srcs": ["VecAdd.cpp"], "include_dirs": [], "defines": [],
                "level": "upper", "synth": "hls", "readable_name": "VecAdd", "ports": [],
                "tasks": {"Middle": [{"step": -1, "args": {}}]}, "fifos": {}
            },
            "Middle": {
                "srcs": ["Middle.cpp"], "include_dirs": [], "defines": [],
                "level": "upper", "synth": "hls", "readable_name": "Middle", "ports": [],
                "tasks": {"Add": [{"step": 0, "args": {}}]}, "fifos": {}
            },
            "Add": {
                "srcs": ["Add.cpp"], "include_dirs": [], "defines": [],
                "level": "lower", "synth": "hls", "readable_name": "Add", "ports": []
            }
        }
    }"#;
    fs::write(
        &compiler,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo 'fake tapacc version 18.0.0'; exit 0; fi\n\
             cat <<'__JSON__'\n{graph}\n__JSON__\n",
        ),
    )
    .unwrap();
    fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("vadd.cpp"), "void VecAdd() {}\n").unwrap();

    let work_dir = root.join("work.out");
    let analyze = |extra: &[&str]| {
        let args = [
            "analyze",
            "-f",
            "vadd.cpp",
            "-t",
            "VecAdd",
            "--target",
            "xilinx-hls",
        ];
        tapa_in(root, &[&args[..], extra].concat())
    };
    let result = analyze(&[]);
    assert!(result.status.success(), "{result:?}");
    let state = work::load(&work_dir).unwrap();
    assert_eq!(state.version, work::VERSION);
    assert_eq!(state.graph.top, "VecAdd");
    assert_eq!(state.graph.target.as_str(), "xilinx-hls");
    assert_eq!(state.graph.cflags, ["-std=c++14"]);
    assert_eq!(state.graph.tasks["VecAdd"].level, tapa_ir::TaskLevel::Upper);
    assert_eq!(state.graph.tasks["Add"].level, tapa_ir::TaskLevel::Lower);
    assert_eq!(state.graph.tasks["Add"].synth, tapa_ir::SynthTarget::Hls);
    assert_eq!(state.flow, work::FlowSettings::default());
    assert_eq!(
        fs::read_to_string(work_dir.join("tapacc.json")).unwrap(),
        format!("{graph}\n"),
        "tapacc.json must hold tapacc's stdout verbatim",
    );

    // A rejected reanalysis can already have replaced the mirrored
    // sources. A later synth or pack must not use the previous graph.
    let mut synthesized = state.clone();
    synthesized.flow.synthed = true;
    work::store(&work_dir, &synthesized).unwrap();
    let error = analyze(&["--aie-location", "Missing:1,1"]);
    assert!(!error.status.success(), "{error:?}");
    assert!(
        String::from_utf8_lossy(&error.stderr).contains("names no task"),
        "{error:?}"
    );
    assert!(matches!(
        work::load(&work_dir),
        Err(CliError::MissingState { .. })
    ));

    let result = analyze(&["--flatten-hierarchy"]);
    assert!(result.status.success(), "{result:?}");
    let flat = work::load(&work_dir).unwrap();
    assert_eq!(
        flat.graph, state.graph,
        "physical flattening must retain detached upper ownership and joined children",
    );
    assert!(flat.flow.flatten_hierarchy);
}

#[test]
fn repacking_custom_rtl_checks_the_original_shell_each_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work.out");
    for subdir in ["rtl", "template"] {
        std::fs::create_dir_all(work.join(subdir)).unwrap();
    }

    let mut graph =
        tapa_ir::TaskGraph::from_json(include_str!("../../testdata/task-graph/vadd.json")).unwrap();
    let task = graph.tasks.get_mut("Add").unwrap();
    task.synth = tapa_ir::SynthTarget::Ignore;
    let mut state = tapa_ir::WorkState::new(graph);
    state.flow.synthed = true;
    tapa_cli::state::work::store(&work, &state).unwrap();

    let shell = "module Add(input wire clk); endmodule";
    let replacement = "module Add(output wire clk); endmodule";
    std::fs::write(work.join("template/Add.v"), shell).unwrap();
    std::fs::write(work.join("rtl/Add.v"), shell).unwrap();
    std::fs::write(dir.path().join("Add.v"), replacement).unwrap();

    // An absent or stale authoring aid must not silence either diagnostic.
    let initial = tapa_in(dir.path(), &["pack"]);
    assert!(initial.status.success(), "{initial:?}");
    assert!(String::from_utf8_lossy(&initial.stderr).contains("empty port shell"));
    for info in [None, Some("{}")] {
        if let Some(info) = info {
            std::fs::write(work.join("templates_info.json"), info).unwrap();
        }
        let result = tapa_in(dir.path(), &["pack", "--custom-rtl", "Add.v"]);
        assert!(result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("does not match template Add ports"),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(work.join("rtl/Add.v")).unwrap(),
            replacement
        );
    }
}
