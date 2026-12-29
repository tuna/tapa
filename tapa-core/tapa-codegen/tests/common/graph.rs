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

/// An HLS design whose entry task is named `top`.
pub fn hls(tasks: impl IntoIterator<Item = (String, Value)>) -> Design {
    design("top", "xilinx-hls", tasks)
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

/// A leaf with an explicit signature and no invocations.
pub fn leaf(name: &str, ports: impl IntoIterator<Item = Value>) -> (String, Value) {
    task(name, "lower", |t| t["ports"] = ports.into_iter().collect())
}

/// An ignored leaf contributes its interface through the RTL template.
pub fn ignored(name: &str, ports: impl IntoIterator<Item = Value>) -> (String, Value) {
    let mut shell = leaf(name, ports);
    shell.1["synth"] = "ignore".into();
    shell
}

/// The two child arguments and parent FIFO describe the same link.
/// A feedback loop uses both ports of one invocation.
pub fn connect_stream(
    top: &mut Value,
    fifo: &str,
    depth: u32,
    (writer, output): (&str, &str),
    (reader, input): (&str, &str),
) {
    for child in [writer, reader] {
        let calls = &mut top["tasks"][child];
        if calls.is_null() {
            *calls = json!([{"args": {}}]);
        }
    }
    top["tasks"][reader][0]["args"][input] = json!({"arg": fifo, "cat": "istream"});
    top["tasks"][writer][0]["args"][output] = json!({"arg": fifo, "cat": "ostream"});
    top["fifos"][fifo] = json!({
        "depth": depth, "produced_by": [writer, 0], "consumed_by": [reader, 0]
    });
}

pub fn port(category: &str, name: &str, ty: &str, width: u32) -> Value {
    json!({"cat": category, "name": name, "type": ty, "width": width})
}

/// Memory metadata describes one host element before HLS chooses a bus.
pub fn typed_mmap_port(name: &str, ty: &str, width: u32) -> Value {
    port("mmap", name, ty, width)
}

pub fn mmap_port(name: &str) -> Value {
    typed_mmap_port(name, "float*", 32)
}

pub fn lanes(mut port: Value, channels: u32) -> Value {
    port["chan_count"] = channels.into();
    port
}

pub fn channelized(port: Value, channels: u32, elements: u32) -> Value {
    let mut port = lanes(port, channels);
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
    leaf(name, [mmap_port(port)])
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
    hls([top, mid, mmap_leaf("leaf", port)])
}

/// Pair each child port with its source in declaration order. Every copy
/// has the same arguments. The top declares its own ports independently.
#[track_caller]
pub fn bound_tasks<A: Into<Value>>(
    child: &str,
    ports: impl IntoIterator<Item = Value>,
    bindings: impl IntoIterator<Item = (Value, A)>,
    count: usize,
) -> [(String, Value); 2] {
    let mut args = json!({});
    let mut formals = Vec::new();
    for (port, source) in bindings {
        let name = port["name"].as_str().unwrap();
        args[name] = json!({"arg": source.into(), "cat": port["cat"]});
        formals.push(port);
    }
    let top = task("top", "upper", |t| {
        t["ports"] = ports.into_iter().collect();
        t["tasks"][child] = Value::Array(vec![json!({"args": args}); count]);
    });
    [top, leaf(child, formals)]
}

/// One memory forwarded to copies of the same leaf. The leaf declares
/// whether its binding is a plain `mmap` or an `async_mmap`.
pub fn memory_tasks(child: &str, memory: Value, port: Value, count: usize) -> [(String, Value); 2] {
    let arg = memory["name"].clone();
    bound_tasks(child, [memory], [(port, arg)], count)
}

pub fn axi_range(bits: u32) -> String {
    if bits > 1 {
        format!(" [{}:0]", bits - 1)
    } else {
        String::new()
    }
}

/// Compact AXI pins for ANSI and non-ANSI HLS modules. The ID range can
/// use a literal upper bound or a parameter from the child.
pub fn compact_axi_declarations(bus: &str, data_width: u32, id_msb: &str) -> Vec<String> {
    use tapa_protocol::{m_axi_compact_ports, AxiWidth, PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH};
    m_axi_compact_ports()
        .map(|pin| {
            let direction = match pin.direction {
                PortDir::Input => "input",
                PortDir::Output => "output",
            };
            let width = if matches!(pin.width_rule(), AxiWidth::Id { .. }) {
                format!(" [{id_msb}:0]")
            } else {
                axi_range(pin.width(data_width, AXI_ADDR_WIDTH, AXI_ID_WIDTH))
            };
            format!("{direction} wire{width} m_axi_{bus}{}", pin.suffix)
        })
        .collect()
}
