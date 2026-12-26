use serde_json::Value as JsonValue;
use std::env;
use std::path::Path;

use crate::common::{
    read_json, require_dir, require_file, run_analyze, workspace_path, Result, VADD_TASKS,
};

const VALID_PORT_CATS: &[&str] = &[
    "istream", "istreams", "ostream", "ostreams", "mmap", "scalar",
];
const VALID_LEVELS: &[&str] = &["upper", "lower"];

// Each task list starts with the top. Only two single-file kernels need
// vendor headers. All use the same test application directory layout.
const APPS: &[(&str, &[&str], bool)] = &[
    ("vadd", VADD_TASKS, false),
    ("bandwidth", &["Bandwidth"], true),
    (
        "cannon",
        &["Cannon", "Gather", "ProcElem", "Scatter"],
        false,
    ),
    ("gemv", &["Gemv"], true),
    (
        "graph",
        &["Graph", "Control", "ProcElem", "UpdateHandler"],
        false,
    ),
    ("jacobi", &["Jacobi", "Mmap2Stream", "Stream2Mmap"], false),
    (
        "network",
        &["Network", "Consume", "Produce", "Switch2x2"],
        false,
    ),
];

pub fn analyze_smoke() -> Result<()> {
    let has_vendor = env::var_os("XILINX_HLS").is_some() || env::var_os("XILINX_VITIS").is_some();
    for &(name, tasks, requires_vendor) in APPS {
        if requires_vendor && !has_vendor {
            eprintln!("SKIP {name}: requires Vitis HLS vendor headers");
            continue;
        }
        let source = format!("tests/apps/{name}/{name}.cpp");
        run_analyze_app(name, tasks, &[&source], &[])?;
    }
    run_analyze_app(
        "multi-file",
        &[
            "MultiFileTop",
            "Produce",
            "Consume",
            // The key names the Combine<float> instantiation.
            "tapa_mangled_Z7CombineIfEvRN4tapa7istreamIT_EES4_RNS0_7ostreamIS2_EEm",
        ],
        &[
            "tests/functional/multi-file/a.cpp",
            "tests/functional/multi-file/b.cpp",
        ],
        &["-Itests/functional/multi-file-ext"],
    )
}

fn run_analyze_app(
    name: &str,
    tasks: &[&str],
    inputs: &[&str],
    extra_cflags: &[&str],
) -> Result<()> {
    let sources: Vec<_> = inputs.iter().map(|source| workspace_path(source)).collect();
    for source in &sources {
        require_file(source)?;
    }
    let source_dir = sources
        .first()
        .and_then(|source| source.parent())
        .ok_or_else(|| format!("{name}: source has no parent"))?;

    let mut cflags = vec![
        format!("-I{}", source_dir.display()),
        format!("-I{}", workspace_path("tapa-lib").display()),
    ];
    for flag in extra_cflags {
        let value = match flag.strip_prefix("-I") {
            Some(dir) => format!("-I{}", workspace_path(dir).display()),
            None => (*flag).to_string(),
        };
        cflags.push(value);
    }
    let (work_dir, output) = run_analyze(
        &workspace_path("tapa-core/tapa"),
        &format!("tapa-analyze-{name}-"),
        tasks[0],
        &sources,
        &cflags,
    )?;

    if !output.status.success() {
        return Err(format!(
            "tapa analyze failed for {name}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    // `tapa analyze` persists exactly one state file plus the verbatim
    // `tapacc` output kept as a debug artifact, and the mirrored source
    // tree the task manifests point into.
    let state_path = work_dir.path().join("tapa.json");
    require_file(&state_path)?;
    require_file(&work_dir.path().join("tapacc.json"))?;
    require_dir(&work_dir.path().join("rewritten"))?;

    let state = read_json(&state_path)?;
    let graph = state
        .get("graph")
        .ok_or_else(|| format!("{name}: tapa.json missing 'graph'"))?;
    validate_graph(graph, work_dir.path(), name, tasks)
}

fn validate_graph(
    graph: &JsonValue,
    work_dir: &Path,
    name: &str,
    expected_tasks: &[&str],
) -> Result<()> {
    let tasks = graph
        .get("tasks")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("{name}: tapa.json graph missing object 'tasks'"))?;
    if tasks.is_empty() {
        return Err(format!("{name}: graph contains no tasks"));
    }
    for expected in expected_tasks {
        if !tasks.contains_key(*expected) {
            let found: Vec<&String> = tasks.keys().collect();
            return Err(format!(
                "{name}: expected task '{expected}' not found; found {found:?}"
            ));
        }
    }
    for (task_name, task) in tasks {
        validate_task(task, task_name, work_dir, name)?;
    }
    let top = expected_tasks[0];
    let top_level = tasks
        .get(top)
        .and_then(|task| task.get("level"))
        .and_then(JsonValue::as_str);
    if top_level != Some("upper") {
        return Err(format!("{name}: top task '{top}' should be upper-level"));
    }
    Ok(())
}

fn validate_task(task: &JsonValue, task_name: &str, work_dir: &Path, app_name: &str) -> Result<()> {
    let ctx = format!("{app_name}/{task_name}");
    let level = task
        .get("level")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| format!("{ctx}: missing string 'level'"))?;
    if !VALID_LEVELS.contains(&level) {
        return Err(format!("{ctx}: invalid level '{level}'"));
    }
    // Per-task synthesis policy. Named `synth` since the flow target moved
    // to the graph root: one fact, one field.
    require_key(task, "synth", &ctx)?;
    // Per-task source manifest: every src names a file the
    // analyze step actually wrote under the rewritten tree.
    let srcs = task
        .get("srcs")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("{ctx}: missing array 'srcs'"))?;
    if srcs.is_empty() {
        return Err(format!("{ctx}: empty srcs"));
    }
    for src in srcs {
        let src = src
            .as_str()
            .ok_or_else(|| format!("{ctx}: srcs entries must be strings, got {src}"))?;
        require_file(&work_dir.join("rewritten").join(src))
            .map_err(|e| format!("{ctx}: manifest src does not exist: {e}"))?;
    }
    require_key(task, "include_dirs", &ctx)?;
    require_key(task, "defines", &ctx)?;
    let ports = task
        .get("ports")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("{ctx}: missing array 'ports'"))?;
    if ports.is_empty() {
        return Err(format!("{ctx}: no ports"));
    }
    for port in ports {
        let port_name = port
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("{ctx}: port missing string 'name'"))?;
        let cat = port
            .get("cat")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("{ctx}/{port_name}: missing string 'cat'"))?;
        if !VALID_PORT_CATS.contains(&cat) {
            return Err(format!("{ctx}/{port_name}: invalid cat '{cat}'"));
        }
    }
    if level == "upper" {
        let subtasks = task
            .get("tasks")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| format!("{ctx}: upper-level task missing object 'tasks'"))?;
        if subtasks.is_empty() {
            return Err(format!("{ctx}: upper-level task has no subtasks"));
        }
        require_key(task, "fifos", &ctx)?;
    }
    Ok(())
}

fn require_key(value: &JsonValue, key: &str, ctx: &str) -> Result<()> {
    if value.get(key).is_none() {
        return Err(format!("{ctx}: missing '{key}'"));
    }
    Ok(())
}
