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

pub fn typed_port(cat: &str, name: &str, ctype: &str, width: u32) -> Value {
    json!({"cat": cat, "name": name, "type": ctype, "width": width})
}

pub fn stream(cat: &str, name: &str, width: u32) -> Value {
    typed_port(cat, name, "float", width)
}

pub fn fifo(depth: u32, producer: (&str, u32), consumer: (&str, u32)) -> Value {
    json!({"depth": depth, "produced_by": producer, "consumed_by": consumer})
}

pub fn ring_shapes(rings: &[crate::Ring]) -> Vec<(&str, bool, u32, u32)> {
    rings
        .iter()
        .map(|r| (r.port.as_str(), r.input, r.frame, r.slots))
        .collect()
}

/// Each wire label has the same spelling in JSON and in plain text.
pub fn check_label<T>(wire: &str, value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + std::str::FromStr + std::fmt::Debug + Eq,
    T::Err: std::fmt::Debug,
{
    let json = format!(r#""{wire}""#);
    assert_eq!(&wire.parse::<T>().unwrap(), value, "{wire}");
    assert_eq!(serde_json::to_string(value).unwrap(), json);
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "{wire}");
}
