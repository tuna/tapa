use serde::Deserialize;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tapa_ir::{TaskGraph, TaskLevel};
use tempfile::TempDir;
use zip::ZipArchive;

pub type Result<T> = std::result::Result<T, String>;

/// The four tasks of the vadd design's task graph.
pub const VADD_TASKS: &[&str] = &["VecAdd", "Mmap2Stream", "Add", "Stream2Mmap"];

pub fn arg_str<'a>(args: &'a [OsString], index: usize, usage: &str) -> Result<&'a str> {
    args.get(index)
        .and_then(|arg| arg.to_str())
        .ok_or_else(|| format!("usage: tapa-test-tools {usage}"))
}

pub fn workspace_path(rel: &str) -> PathBuf {
    let rel = rel.trim_start_matches("_main/");
    let path = Path::new(rel);
    if path.exists() {
        return path.to_path_buf();
    }
    let workspace = env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".to_string());
    for env_var in ["TEST_SRCDIR", "RUNFILES_DIR"] {
        if let Ok(base) = env::var(env_var) {
            let base = Path::new(&base);
            let mut candidates = vec![base.join(&workspace).join(rel)];
            if workspace != "_main" {
                candidates.push(base.join("_main").join(rel));
            }
            candidates.push(base.join(rel));
            for candidate in candidates {
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }
    path.to_path_buf()
}

/// Read the emitted graph using the compiler's port and binding rules.
pub fn read_graph(work_dir: &Path) -> Result<TaskGraph> {
    let path = work_dir.join(tapa_ir::work_state::FILE_NAME);
    let data = fs::read_to_string(&path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let state: serde_json::Value = serde_json::from_str(&data)
        .map_err(|error| format!("invalid JSON {}: {error}", path.display()))?;
    let raw = &state["graph"];
    let graph = TaskGraph::deserialize(raw)
        .map_err(|error| format!("invalid graph in {}: {error}", path.display()))?;
    graph.validate().map_err(|error| error.to_string())?;
    // Readers default an absent FIFO map. The emitter must still write
    // one for every upper task, even when the map is empty.
    for (name, task) in &graph.tasks {
        if task.level == TaskLevel::Upper && raw["tasks"][name].get("fifos").is_none() {
            return Err(format!("task '{name}' missing 'fifos'"));
        }
    }
    Ok(graph)
}

pub fn require_file(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Err(format!("missing file {}", path.display()));
    }
    Ok(())
}

pub fn require_dir(path: &Path) -> Result<()> {
    if !path.is_dir() {
        return Err(format!("missing directory {}", path.display()));
    }
    Ok(())
}

pub fn archive_text(archive: &mut ZipArchive<File>, name: &str) -> Result<String> {
    let mut file = archive
        .by_name(name)
        .map_err(|_| format!("zip missing {name}"))?;
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut file, &mut contents)
        .map_err(|error| format!("failed to read {name}: {error}"))?;
    Ok(contents)
}

/// Run `tapa analyze` in a fresh temp work dir and hand back the work dir
/// and process output; the caller owns the exit-status policy.
pub fn run_analyze(
    tapa: &Path,
    work_dir_prefix: &str,
    top: &str,
    inputs: &[PathBuf],
    cflags: &[String],
) -> Result<(TempDir, Output)> {
    let work_dir = TempDir::with_prefix(work_dir_prefix)
        .map_err(|error| format!("failed to create temp dir: {error}"))?;
    let mut command = Command::new(tapa);
    command
        .arg("--work-dir")
        .arg(work_dir.path())
        .arg("analyze");
    for input in inputs {
        command.arg("--input").arg(input);
    }
    command.arg("--top").arg(top);
    for flag in cflags {
        command.arg("--cflags").arg(flag);
    }
    let output = command
        .output()
        .map_err(|error| format!("failed to run {}: {error}", tapa.display()))?;
    Ok((work_dir, output))
}
