//! Shared task-graph inputs for tests of semantics and transformations.

use serde_json::{json, Value};

use crate::{graph::SCHEMA_VERSION, Target};

/// Keep source metadata out of tests concerned with ports, FIFOs and invokes.
/// Return a document so tests can exercise either parser or deliberately
/// construct invalid input before validation.
pub fn graph(top: &str, target: Target, mut tasks: Value) -> Value {
    for (name, task) in tasks.as_object_mut().expect("task map") {
        let task = task.as_object_mut().expect("task");
        task.entry("readable_name").or_insert_with(|| json!(name));
        task.entry("srcs")
            .or_insert_with(|| json!([format!("{name}.cpp")]));
        task.entry("include_dirs").or_insert_with(|| json!([]));
        task.entry("defines").or_insert_with(|| json!([]));
        task.entry("synth").or_insert_with(|| json!("hls"));
    }
    json!({"schema_version": SCHEMA_VERSION, "top": top, "target": target, "tasks": tasks})
}

pub fn hls(top: &str, tasks: Value) -> Value {
    graph(top, Target::XilinxHls, tasks)
}

pub fn arg(name: &str, cat: &str) -> Value {
    json!({"arg": name, "cat": cat})
}
