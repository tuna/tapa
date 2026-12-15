//! HLS task fixtures shared by the pass tests and complete RTL generation.

use serde_json::{json, Value};
use tapa_ir::Design;

/// A fixture carries its graph key with its definition. Move both into
/// the wire schema together, as the frontend would.
pub fn design(top: &str, target: &str, tasks: impl IntoIterator<Item = (String, Value)>) -> Design {
    let mut graph = json!({"top": top, "target": target});
    graph["tasks"] = tasks.into_iter().collect();
    serde_json::from_value(graph).expect("valid design fixture JSON")
}

/// Set only the fields that differ from an HLS task with no ports or children.
pub fn task(name: &str, level: &str, f: impl FnOnce(&mut Value)) -> (String, Value) {
    let (name, mut t) = plain(name, level);
    f(&mut t);
    (name, t)
}

pub fn plain(name: &str, level: &str) -> (String, Value) {
    let t = json!({
        "readable_name": name,
        "level": level,
        "srcs": [format!("{name}.cpp")],
        "include_dirs": [],
        "defines": [],
        "synth": "hls",
        "ports": [],
        "tasks": {},
        "fifos": {},
    });
    (name.into(), t)
}
