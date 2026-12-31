//! Run each frontend application once. The manifest names the independent
//! properties to check on its graph and its rewritten translation units.

use serde::Deserialize;
use std::cell::LazyCell;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::Output;
use tapa_ir::TaskGraph;

use crate::common::{read_graph, require_file, run_analyze, workspace_path, Result, VADD_TASKS};

/// Manifest location, relative to the workspace root.
const MANIFEST: &str = "tests/functional/multi-file/testdata/capabilities.json";
/// Positive-control app analyzed by `sanity_vadd_analyze`.
const VADD_SOURCE: &str = "tests/apps/vadd/vadd.cpp";
/// The multi-file app under test.
const APP_A: &str = "tests/functional/multi-file/a.cpp";
const APP_B: &str = "tests/functional/multi-file/b.cpp";
/// Include dir outside the app dir, reached via `-I`.
const APP_EXT_INCLUDE: &str = "tests/functional/multi-file-ext";

#[derive(Deserialize)]
struct Manifest {
    capabilities: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    /// One line: the contract this entry pins.
    note: String,
}

struct Analysis {
    graph: TaskGraph,
    // Manifest order matters when a task compiles more than one unit.
    texts: Vec<(String, String)>,
}

/// A compiler failure belongs in each affected row. A harness error
/// (e.g. a missing input or unreadable output) aborts the test.
enum AnalyzeOutcome {
    Success(Analysis),
    Failure(String),
}

type Probe = fn(&Analysis) -> Result<()>;

pub fn mf_capabilities() -> Result<()> {
    let manifest: Manifest = serde_json::from_str(
        &fs::read_to_string(workspace_path(MANIFEST))
            .map_err(|error| format!("failed to read {MANIFEST}: {error}"))?,
    )
    .map_err(|error| format!("invalid manifest {MANIFEST}: {error}"))?;

    let vadd = LazyCell::new(|| {
        let source = workspace_path(VADD_SOURCE);
        let dir = source
            .parent()
            .ok_or_else(|| format!("source has no parent: {}", source.display()))?;
        let include = format!("-I{}", dir.display());
        tapa_analyze("VecAdd", &[source], include)
    });
    let multi = LazyCell::new(|| {
        let sources = [workspace_path(APP_A), workspace_path(APP_B)];
        let include = format!("-I{}", workspace_path(APP_EXT_INCLUDE).display());
        tapa_analyze("MultiFileTop", &sources, include)
    });

    let mut table = String::new();
    writeln!(table, "{:<27} {:<7} note", "capability", "actual")
        .expect("write to String cannot fail");
    let mut failures = Vec::new();
    for entry in &manifest.capabilities {
        let (run, probe): (&Result<AnalyzeOutcome>, Probe) = match entry.name.as_str() {
            "sanity_vadd_analyze" => (&vadd, sanity_vadd_analyze),
            "multi_tu_analyze" => (&multi, multi_tu_analyze),
            "macro_invoke_seen" => (&multi, macro_invoke_seen),
            "synthesis_branch_preserved" => (&multi, synthesis_branch_preserved),
            "header_not_inlined" => (&multi, header_not_inlined),
            "line_directive_present" => (&multi, line_directive_present),
            name => return Err(format!("unknown capability '{name}' in {MANIFEST}")),
        };
        let result = match run.as_ref().map_err(Clone::clone)? {
            AnalyzeOutcome::Success(app) => probe(app),
            AnalyzeOutcome::Failure(reason) => Err(reason.clone()),
        };
        let actual = match result {
            Ok(()) => "pass".to_string(),
            Err(reason) => {
                failures.push(format!("  {}: {reason}", entry.name));
                format!("fail ({reason})")
            }
        };
        writeln!(table, "{:<27} {:<7} {}", entry.name, actual, entry.note)
            .expect("write to String cannot fail");
    }
    println!("{table}");
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!(
        "capability contracts failed:\n{}\nsee the notes in {MANIFEST}",
        failures.join("\n"),
    ))
}

fn sanity_vadd_analyze(app: &Analysis) -> Result<()> {
    let actual: Vec<_> = app.graph.tasks.keys().map(String::as_str).collect();
    let mut expected = VADD_TASKS.to_vec();
    expected.sort_unstable();
    if actual != expected {
        return Err(format!("tasks are {actual:?}, expected {expected:?}"));
    }
    Ok(())
}

fn multi_tu_analyze(app: &Analysis) -> Result<()> {
    let tasks = &app.graph.tasks;
    for name in ["MultiFileTop", "Produce", "Consume"] {
        if !tasks.contains_key(name) {
            let found: Vec<_> = tasks.keys().collect();
            return Err(format!(
                "task '{name}' missing from the graph; found {found:?}"
            ));
        }
    }
    let readable: Vec<_> = tasks
        .values()
        .map(|task| task.readable_name.as_str())
        .collect();
    if !readable.contains(&"Combine<float>") {
        return Err(format!(
            "no task with readable_name 'Combine<float>'; readable names: {readable:?}"
        ));
    }
    Ok(())
}

fn macro_invoke_seen(app: &Analysis) -> Result<()> {
    let top = app
        .graph
        .tasks
        .get("MultiFileTop")
        .ok_or_else(|| "graph has no task 'MultiFileTop'".to_string())?;
    if top.tasks.get("Consume").is_none_or(Vec::is_empty) {
        let found: Vec<_> = top.tasks.keys().collect();
        return Err(format!(
            "MultiFileTop does not instantiate Consume; instances: {found:?}"
        ));
    }
    Ok(())
}

fn synthesis_branch_preserved(app: &Analysis) -> Result<()> {
    let (_, code) = app
        .texts
        .iter()
        .find(|(name, _)| name == "Produce")
        .ok_or_else(|| "no task named 'Produce'".to_string())?;
    let missing: Vec<_> = ["kLanes = 4", "kLanes = 1"]
        .into_iter()
        .filter(|arm| !code.contains(arm))
        .map(|arm| format!("`{arm}`"))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Produce's HLS text lacks {} (an #ifdef arm was baked in)",
            missing.join(" and ")
        ));
    }
    Ok(())
}

fn header_not_inlined(app: &Analysis) -> Result<()> {
    if let Some((name, _)) = app
        .texts
        .iter()
        .find(|(_, code)| code.contains("a_q.read() + b_q.read()"))
    {
        return Err(format!(
            "Combine body from multi-file.h is inlined into task '{name}'"
        ));
    }
    Ok(())
}

fn line_directive_present(app: &Analysis) -> Result<()> {
    if app.texts.iter().any(|(_, code)| {
        code.lines()
            .any(|line| line.trim_start().starts_with("#line"))
    }) {
        Ok(())
    } else {
        Err("no '#line' directive in any task's HLS text".to_string())
    }
}

fn tapa_analyze(top: &str, inputs: &[PathBuf], include: String) -> Result<AnalyzeOutcome> {
    let tapa = workspace_path("tapa-core/tapa");
    require_file(&tapa)?;
    for input in inputs {
        require_file(input)?;
    }
    // The mirror treats tapa-lib as vendor support, outside the user's tree.
    let flags = [
        include,
        format!("-isystem{}", workspace_path("tapa-lib").display()),
    ];
    let (work_dir, output) = run_analyze(&tapa, "tapa-capabilities-", top, inputs, &flags)?;
    if !output.status.success() {
        return Ok(AnalyzeOutcome::Failure(one_line_reason(&output)));
    }
    let graph = read_graph(work_dir.path())?;
    let rewritten = work_dir.path().join("rewritten");
    let mut texts = Vec::new();
    for (name, task) in &graph.tasks {
        if task.srcs.is_empty() {
            return Err(format!("task '{name}' has empty srcs"));
        }
        for src in &task.srcs {
            let text = fs::read_to_string(rewritten.join(src))
                .map_err(|e| format!("task '{name}': cannot read rewritten src '{src}': {e}"))?;
            if text.is_empty() {
                return Err(format!("task '{name}': rewritten src '{src}' is empty"));
            }
            texts.push((name.clone(), text));
        }
    }
    Ok(AnalyzeOutcome::Success(Analysis { graph, texts }))
}

/// One line naming why `tapa analyze` failed: the first line containing
/// "error", falling back to the first non-empty line, then the exit
/// status — enough to read a table row without dumping the whole log.
fn one_line_reason(output: &Output) -> String {
    let mut first = None;
    for stream in [&output.stderr, &output.stdout] {
        let text = String::from_utf8_lossy(stream);
        for line in text.lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            if line.contains("error") {
                return line.to_string();
            }
            if first.is_none() {
                first = Some(line.to_string());
            }
        }
    }
    first.unwrap_or_else(|| format!("exit status {}", output.status))
}
