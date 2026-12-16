//! Drive the production `tapa analyze` command and check the raw `tapacc`
//! graph with both the strict Rust parser and the wire spellings promised
//! by the C++ producer. The per-task sources live in the same work dir.
//!
//! `//tapa-core:tapacc_conformance_test` supplies runfile paths and requires
//! the test to run. Plain `cargo test` has no staged Clang toolchain.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use tapa_ir::{TaskGraph, TaskLevel};
use walkdir::WalkDir;

const ENV_TAPA: &str = "TAPA_CONFORMANCE_TAPA";
const ENV_REQUIRED: &str = "TAPA_CONFORMANCE_REQUIRED";
const TOP: &str = "VecAdd";

// Hardware name, readable C++ name and synthesis policy.
type ExpectedTask = (&'static str, &'static str, &'static str);
const TOP_TASK: ExpectedTask = (TOP, TOP, "hls");
const READ: ExpectedTask = ("Mmap2Stream", "Mmap2Stream", "hls");
const WRITE: ExpectedTask = ("Stream2Mmap", "Stream2Mmap", "hls");
const VADD_TASKS: &[ExpectedTask] = &[TOP_TASK, READ, WRITE, ("Add", "Add", "hls")];

struct Kernel {
    env: &'static str,
    tasks: &'static [ExpectedTask],
    flows: &'static [&'static str],
}

const KERNELS: &[Kernel] = &[
    Kernel {
        env: "TAPA_CONFORMANCE_VADD",
        tasks: VADD_TASKS,
        flows: &["xilinx-hls", "xilinx-vitis", "xilinx-slash"],
    },
    Kernel {
        env: "TAPA_CONFORMANCE_ASYNC_MMAP",
        tasks: VADD_TASKS,
        flows: &["xilinx-hls", "xilinx-vitis"],
    },
    Kernel {
        env: "TAPA_CONFORMANCE_TEMPLATED",
        tasks: &[
            TOP_TASK,
            (
                "tapa_mangled_Z3AddILi1EEvRN4tapa7istreamIfEERNS1_IiEERNS0_7ostreamIfEEm",
                "Add<1>",
                "hls",
            ),
            (
                "tapa_mangled_Z11Mmap2StreamIKffEvN4tapa4mmapIT_EEmRNS1_7ostreamIT0_EE",
                "Mmap2Stream<const float, float>",
                "hls",
            ),
            (
                "tapa_mangled_Z11Mmap2StreamIKfiEvN4tapa4mmapIT_EEmRNS1_7ostreamIT0_EE",
                "Mmap2Stream<const float, int>",
                "hls",
            ),
            (
                "tapa_mangled_Z11Stream2MmapIN4tapa4mmapIfEEfLin1EEvRNS0_7istreamIT0_EET_m",
                "Stream2Mmap<tapa::mmap<float>, float, -1>",
                "hls",
            ),
            (
                "tapa_mangled_Z5RelayILi0EEvRN4tapa7istreamIfEERNS0_7ostreamIfEEm",
                "Relay<0>",
                "hls",
            ),
            (
                "tapa_mangled_Z5ShiftILi0EEvRN4tapa7istreamIfEERNS0_7ostreamIfEEm",
                "Shift<0>",
                "hls",
            ),
            (
                "tapa_mangled_Z5ShiftILi2EEvRN4tapa7istreamIfEERNS0_7ostreamIfEEm",
                "Shift<2>",
                "hls",
            ),
        ],
        flows: &["xilinx-hls"],
    },
    Kernel {
        env: "TAPA_CONFORMANCE_IGNORE",
        // `Add` is inside the ignored `Add_Upper` and must be absent.
        tasks: &[TOP_TASK, READ, WRITE, ("Add_Upper", "Add_Upper", "ignore")],
        flows: &["xilinx-hls"],
    },
];

fn runfile(var: &str) -> PathBuf {
    let value = env::var(var).unwrap_or_else(|e| panic!("{var} must be set and UTF-8 ({e})"));
    let rel = value.trim_start_matches("_main/");
    let workspace = env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".into());
    let bases = ["RUNFILES_DIR", "TEST_SRCDIR"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from);
    let candidates = bases.flat_map(|base| {
        [
            base.join(&workspace).join(rel),
            base.join("_main").join(rel),
            base.join(rel),
        ]
    });
    std::iter::once(PathBuf::from(rel))
        .chain(candidates)
        .find(|path| path.exists())
        .and_then(|path| path.canonicalize().ok())
        .unwrap_or_else(|| panic!("{var}={value} does not resolve to an existing runfile"))
}

#[test]
fn tapacc_stdout_conforms_to_tapa_ir_schema() {
    if env::var_os(ENV_TAPA).is_none() {
        assert!(
            env::var_os(ENV_REQUIRED).is_none(),
            "{ENV_REQUIRED} is set but {ENV_TAPA} is not. Check the Bazel cargo_env block.",
        );
        eprintln!(
            "{ENV_TAPA} unset, skipping. Run `bazel test //tapa-core:tapacc_conformance_test` on Linux."
        );
        return;
    }

    let tapa = runfile(ENV_TAPA);
    // Resolve all inputs before running the first compiler.
    let inputs: Vec<_> = KERNELS
        .iter()
        .map(|kernel| (kernel, runfile(kernel.env)))
        .collect();
    for (kernel, path) in inputs {
        for flow in kernel.flows {
            analyze(&tapa, &path, flow, kernel.tasks);
        }
    }
}

fn analyze(tapa: &Path, kernel: &Path, flow: &str, expected: &[ExpectedTask]) {
    let work = tempfile::TempDir::with_prefix(format!("tapacc-conformance-{flow}-")).unwrap();
    let dir = kernel.parent().expect("kernel .cpp has a parent directory");
    let output = Command::new(tapa)
        .arg("--work-dir")
        .arg(work.path())
        .args(["analyze", "--input"])
        .arg(kernel)
        .args(["--top", TOP, "--target", flow, "--cflags"])
        .arg(format!("-I{}", dir.display()))
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", tapa.display()));

    let case = format!("{} (--target {flow})", kernel.display());
    assert!(
        output.status.success(),
        "tapa analyze failed for {case} ({})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // Analyze saves these bytes before adding the user's compiler flags.
    let path = work.path().join("tapacc.json");
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let graph = TaskGraph::from_json(&raw).unwrap_or_else(|e| {
        panic!("{case}: tapacc's stdout does not conform to the tapa-ir schema: {e}\nraw tapacc output:\n{raw}")
    });
    assert_eq!(graph.top, TOP, "{case}: wrong top");
    assert_eq!(graph.target.as_str(), flow, "{case}: wrong flow");
    assert_eq!(
        graph.tasks[TOP].level,
        TaskLevel::Upper,
        "{case}: top level"
    );
    // Keep these checks independent of any aliases or defaults the Rust
    // schema may accept for older graphs.
    let wire: Value = serde_json::from_str(&raw).expect("tapacc emits JSON");
    assert_eq!(wire["target"], flow, "{case}: wire flow");
    let root = work.path().join("rewritten");
    check_tasks(&graph, &wire, expected, &root, &case);
    check_includes(&root, &case);
}

fn check_tasks(
    graph: &TaskGraph,
    wire: &Value,
    expected: &[ExpectedTask],
    root: &Path,
    case: &str,
) {
    let tasks = wire["tasks"].as_object().expect("tapacc emits a task map");
    for &(name, readable, synth) in expected {
        let context = format!("{case}: task `{name}`");
        let task = graph
            .tasks
            .get(name)
            .unwrap_or_else(|| panic!("{context} missing, got {:?}", graph.tasks.keys()));
        let encoded = &tasks[name];
        assert_eq!(task.synth.as_str(), synth, "{context}: synthesis policy");
        assert_eq!(encoded["synth"], synth, "{context}: wire synth");
        assert_eq!(task.readable_name, readable, "{context}: C++ name");
        assert_eq!(
            encoded["readable_name"], readable,
            "{context}: wire readable_name"
        );
        for (field, values) in [
            ("include_dirs", &task.include_dirs),
            ("defines", &task.defines),
            ("srcs", &task.srcs),
        ] {
            assert_eq!(encoded[field], json!(values), "{context}: {field}");
        }
        assert!(!task.srcs.is_empty(), "{context}: empty source manifest");
        for src in &task.srcs {
            let path = root.join(src);
            let file = fs::metadata(&path)
                .unwrap_or_else(|e| panic!("{context}: source {}: {e}", path.display()));
            assert!(
                file.is_file() && file.len() > 0,
                "{context}: expected non-empty source file `{src}`"
            );
        }
    }
    assert_eq!(
        tasks.len(),
        expected.len(),
        "{case}: task set {:?}",
        tasks.keys()
    );
}

// Only the analysis command force-includes the shim. Synthesis needs the
// original system include in the source tree, possibly in a user header.
fn check_includes(root: &Path, case: &str) {
    let mut saw_tapa = false;
    for entry in WalkDir::new(root).follow_links(true) {
        let entry = entry.unwrap_or_else(|e| panic!("{case}: read rewritten tree: {e}"));
        if entry.file_type().is_dir() {
            continue;
        }
        let path = entry.path();
        let text = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("{case}: read {}: {e}", path.display()));
        assert!(
            !text.contains("__tapacc_shim"),
            "{case}: {} embeds the analysis shim",
            path.display()
        );
        saw_tapa |= text.contains("#include <tapa.h>");
    }
    assert!(
        saw_tapa,
        "{case}: no mirrored file spells `#include <tapa.h>`"
    );
}
