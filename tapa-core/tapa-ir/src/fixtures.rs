//! Shared task-graph inputs for tests of semantics and transformations.

use serde_json::Value;

use crate::Target;

#[path = "../tests/common/document.rs"]
mod document;
pub use document::{arg, fifo, graph, parse, task_graph, typed_port};

#[path = "../tests/common/checks.rs"]
mod checks;
pub use checks::expect_error;

#[track_caller]
pub fn assert_endpoint(end: Option<&crate::EndpointRef>, task: &str, index: u32) {
    let actual = end.map(|e| (e.0.as_str(), e.1));
    assert_eq!(actual, Some((task, index)));
}

pub fn hls(top: &str, tasks: Value) -> Value {
    graph(top, Target::XilinxHls, tasks)
}

pub fn stream(cat: &str, name: &str, width: u32) -> Value {
    let mut port = typed_port(cat, name, "float", width);
    if matches!(cat, "istreams" | "ostreams") {
        port["chan_count"] = Value::from(1);
    }
    port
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
