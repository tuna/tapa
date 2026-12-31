use tapa_ir::TaskLevel;

use crate::common::{
    read_graph, require_dir, require_file, run_analyze, workspace_path, Result, VADD_TASKS,
};

// The first task in each application is its top.
const APPS: &[(&str, &[&str])] = &[
    ("vadd", VADD_TASKS),
    ("bandwidth", &["Bandwidth", "Copy"]),
    ("cannon", &["Cannon", "Gather", "ProcElem", "Scatter"]),
    ("gemv", &["Gemv", "GemvCore"]),
    ("graph", &["Graph", "Control", "ProcElem", "UpdateHandler"]),
    ("jacobi", &["Jacobi", "Mmap2Stream", "Stream2Mmap"]),
    ("network", &["Network", "Consume", "Produce", "Switch2x2"]),
];

pub fn analyze_smoke() -> Result<()> {
    for &(name, tasks) in APPS {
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

    let work = work_dir.path();
    require_file(&work.join("tapacc.json"))?;
    let rewritten = work.join("rewritten");
    require_dir(&rewritten)?;
    let graph = read_graph(work)?;
    for &expected in tasks {
        if !graph.tasks.contains_key(expected) {
            let found: Vec<_> = graph.tasks.keys().collect();
            return Err(format!(
                "{name}: expected task '{expected}' not found; found {found:?}"
            ));
        }
    }
    let top = tasks[0];
    if graph.top != top || graph.tasks[top].level != TaskLevel::Upper {
        return Err(format!("{name}: expected upper-level top task '{top}'"));
    }
    for (task_name, task) in &graph.tasks {
        let ctx = format!("{name}/{task_name}");
        if task.srcs.is_empty() {
            return Err(format!("{ctx}: empty srcs"));
        }
        for src in &task.srcs {
            require_file(&rewritten.join(src))
                .map_err(|e| format!("{ctx}: manifest src does not exist: {e}"))?;
        }
        if task.ports.is_empty() {
            return Err(format!("{ctx}: no ports"));
        }
        if task.level == TaskLevel::Upper && task.tasks.is_empty() {
            return Err(format!("{ctx}: upper-level task has no subtasks"));
        }
    }
    Ok(())
}
