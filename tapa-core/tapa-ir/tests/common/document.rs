//! Task-graph wire inputs shared across the IR, floorplanner and CLI tests.

use serde_json::{json, Value};
use tapa_ir::{graph::SCHEMA_VERSION, Target, TaskGraph};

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

pub fn arg(name: &str, cat: &str) -> Value {
    json!({"arg": name, "cat": cat})
}

pub fn typed_port(cat: &str, name: &str, ctype: &str, width: u32) -> Value {
    json!({"cat": cat, "name": name, "type": ctype, "width": width})
}

pub fn fifo(depth: u32, producer: (&str, u32), consumer: (&str, u32)) -> Value {
    json!({"depth": depth, "produced_by": producer, "consumed_by": consumer})
}

/// Parse the finished document through the same schema checks as a real input.
#[track_caller]
pub fn parse(graph: &Value) -> TaskGraph {
    TaskGraph::from_json(&graph.to_string()).expect("parse fixture graph")
}

#[track_caller]
pub fn task_graph(top: &str, target: Target, tasks: Value) -> TaskGraph {
    parse(&graph(top, target, tasks))
}
