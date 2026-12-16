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

/// Memory metadata describes one host element before HLS chooses a bus.
pub fn typed_mmap_port(name: &str, ty: &str, width: u32) -> Value {
    json!({"cat": "mmap", "name": name, "type": ty, "width": width})
}

pub fn mmap_port(name: &str) -> Value {
    typed_mmap_port(name, "float*", 32)
}

pub fn channelized(mut port: Value, channels: u32, elements: u32) -> Value {
    port["chan_count"] = channels.into();
    port["chan_size"] = elements.into();
    port
}

pub fn hmap_port(name: &str, channels: u32) -> Value {
    channelized(mmap_port(name), channels, 1024)
}

pub fn mmap_arg(name: &str) -> Value {
    json!({"arg": name, "cat": "mmap"})
}

pub fn mmap_leaf(name: &str, port: &str) -> (String, Value) {
    task(name, "lower", |t| {
        t["ports"] = json!([mmap_port(port)]);
    })
}

/// Each (child, formal) pair invokes one task sharing the same memory.
/// Repeated pairs are separate instances in source order.
pub fn memory_parent(name: &str, memory: Value, calls: &[(&str, &str)]) -> (String, Value) {
    let arg = mmap_arg(memory["name"].as_str().unwrap());
    let mut children = std::collections::BTreeMap::<_, Vec<_>>::new();
    for &(child, port) in calls {
        children
            .entry(child)
            .or_default()
            .push(json!({"args": {(port): arg}}));
    }
    task(name, "upper", |t| {
        t["ports"] = Value::Array(vec![memory]);
        t["tasks"] = json!(children);
    })
}

/// The top shares a memory between a leaf and an upper task which
/// forwards its own port to two more instances of the same leaf.
pub fn nested_shared_mmap(memory: Value, port: &str) -> Design {
    let top = memory_parent("top", memory, &[("leaf", port), ("mid", "data")]);
    let mid = memory_parent("mid", mmap_port("data"), &[("leaf", port); 2]);
    design("top", "xilinx-hls", [top, mid, mmap_leaf("leaf", port)])
}

/// One memory forwarded to copies of the same leaf. The leaf declares
/// whether its binding is a plain `mmap` or an `async_mmap`.
pub fn memory_tasks(child: &str, memory: Value, port: Value, count: usize) -> [(String, Value); 2] {
    let formal = port["name"].as_str().unwrap();
    let arg = json!({"arg": memory["name"], "cat": port["cat"]});
    let call = json!({"args": {(formal): arg}});
    let top = task("top", "upper", |t| {
        t["ports"] = Value::Array(vec![memory]);
        t["tasks"][child] = Value::Array(vec![call; count]);
    });
    let leaf = task(child, "lower", |t| t["ports"] = Value::Array(vec![port]));
    [top, leaf]
}
