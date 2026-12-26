//! Test-only fixture builders shared across the step test modules:
//! the mock floorplan publication marker, a JSON [`WorkState`] parser,
//! task, port and ZIP builders, and a minimal [`CliContext`].

use std::collections::BTreeMap;
use std::path::Path;

use tapa_ir::{ArgCategory, FloorplanResult, Target, Task, TaskLevel, WorkState};

use crate::context::CliContext;

#[path = "../../tapa-ir/tests/common/document.rs"]
mod document;
pub use document::{arg, fifo, typed_port};
#[path = "../../tapa-ir/tests/common/tasks.rs"]
mod tasks;
pub use tasks::{graph, port, task};

pub fn aie_compiler_report(kernel: &str) -> serde_json::Value {
    serde_json::json!({
        "blockTypes": {"kernel": {"type": "function", "function": format!("tapa_aie_{kernel}")}},
        "blockInstances": {"k": {"blockType": "kernel", "fabric": "me"}},
        "mapping": {"blockInstanceMapping": {
            "k": {"coreInfo": {"column": 1, "row": 0}}
        }}
    })
}

/// One placed kernel and the program memory map of its tile.
pub fn aie_reports(kernel: &str, bytes: u64) -> [(&'static str, String); 2] {
    [
        (
            "Work/reports/compiler_report.json",
            aie_compiler_report(kernel).to_string(),
        ),
        (
            "Work/aie/1_0/Release/1_0.map",
            format!("Memory map for memory 'PM':\n  Width = 8 bits\n  Used = {bytes}\n"),
        ),
    ]
}

/// Build the ZIP bytes for a tool result or an on-disk input fixture.
#[track_caller]
pub fn zip_bytes<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Vec<u8> {
    use std::io::{Cursor, Write as _};

    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .expect("start ZIP entry");
        zip.write_all(bytes).expect("write ZIP entry");
    }
    zip.finish().expect("finish ZIP").into_inner()
}

/// An empty floorplan publication marker: its presence alone flips the
/// floorplan path, so regions and routes are irrelevant here.
pub fn mock_floorplan_result(device: &str, grid: (u32, u32)) -> FloorplanResult {
    FloorplanResult {
        device: device.to_string(),
        grid,
        regions: BTreeMap::new(),
        routes: Vec::new(),
        slot_usage: BTreeMap::new(),
    }
}

/// A Vitis checkpoint with the declared interface and child bindings.
pub fn vitis_state(top: &str, tasks: serde_json::Value) -> WorkState {
    WorkState::new(document::task_graph(top, Target::XilinxVitis, tasks))
}

/// The default source and C++ name of a task called `Top`.
pub fn top_task(level: TaskLevel) -> Task {
    Task {
        level,
        readable_name: "Top".into(),
        ..task("Top")
    }
}

/// A single-task checkpoint. Callers supply the exact top interface.
pub fn state_with_top(target: Target, top: Task) -> WorkState {
    WorkState::new(graph("Top", target, [("Top", top)]))
}

/// Single HLS kernel with a 32-bit scalar control interface.
pub fn scalar_top() -> WorkState {
    let mut top = top_task(TaskLevel::Lower);
    top.ports.push(port("n", ArgCategory::Scalar, "int", 32));
    state_with_top(Target::XilinxVitis, top)
}

/// A minimal context rooted at `work_dir`: no remote runner.
pub fn ctx_at(work_dir: &Path) -> CliContext {
    CliContext {
        work_dir: work_dir.to_path_buf(),
        remote_config: None,
    }
}
