//! Shared task graphs for graph construction, partitioning and routing tests.

use super::{DirectedNet, FloorGraph, MemoryInterface, NetKind};
use std::collections::BTreeMap;
use tapa_ir::{
    async_mmap_bridge_instance_name, Area, Arg, ArgCategory, AxiChannelWidths, AxiEndpoint,
    EndpointRef, InterconnectDefinition, MemoryBank, Target, Task, TaskGraph, TaskInstance,
    TaskLevel,
};

#[path = "../../../tapa-ir/tests/common/document.rs"]
mod document;
pub use document::{arg, fifo, task_graph, typed_port};
#[path = "../../../tapa-ir/tests/common/tasks.rs"]
mod tasks;

fn task(name: &str, level: TaskLevel, area: Area) -> Task {
    Task {
        level,
        readable_name: name.into(),
        self_area: Some(area),
        ..tasks::task(name)
    }
}

fn call() -> TaskInstance {
    TaskInstance {
        name: None,
        args: BTreeMap::new(),
        step: 0,
        position: 0,
    }
}

/// One invocation per leaf, with empty argument and port lists.
pub fn design(top: &str, leaves: &[(&str, Area)]) -> TaskGraph {
    let mut root = task(top, TaskLevel::Upper, Area::default());
    let children = leaves.iter().map(|&(name, area)| {
        root.tasks.insert(name.into(), vec![call()]);
        (name, task(name, TaskLevel::Lower, area))
    });
    let mut graph = tasks::graph(top, Target::XilinxHls, children);
    graph.tasks.insert(top.into(), root);
    graph
}

/// Declare both endpoints and their bindings together. Keep the FIFO
/// name independent from the leaf port names.
pub fn connect(
    graph: &mut TaskGraph,
    fifo: &str,
    (src, output): (&str, &str),
    (dst, input): (&str, &str),
    width: u32,
    depth: u32,
) {
    for (name, port, cat) in [
        (src, output, ArgCategory::Ostream),
        (dst, input, ArgCategory::Istream),
    ] {
        let leaf = graph.tasks.get_mut(name).unwrap();
        leaf.ports
            .push(tasks::port(port, cat, &format!("ap_uint<{width}>"), width));
        let top = graph.tasks.get_mut(&graph.top).unwrap();
        top.tasks.get_mut(name).unwrap()[0]
            .args
            .insert(port.into(), Arg::named(fifo, cat));
    }
    graph.tasks.get_mut(&graph.top).unwrap().fifos.insert(
        fifo.into(),
        InterconnectDefinition {
            depth: Some(depth),
            produced_by: Some(EndpointRef(src.into(), 0)),
            consumed_by: Some(EndpointRef(dst.into(), 0)),
        },
    );
}

/// Expected counts in Area field order, independent of the input fixtures.
pub fn expected_area([lut, ff, bram_18k, dsp, uram]: [u64; 5]) -> Area {
    Area {
        lut,
        ff,
        bram_18k,
        dsp,
        uram,
    }
}

pub fn logic_area(lut: u64, ff: u64) -> Area {
    Area {
        lut,
        ff,
        ..Area::default()
    }
}

pub fn vadd_graph() -> TaskGraph {
    vadd_with_fifo("fifo")
}

pub fn vadd_with_fifo(fifo: &str) -> TaskGraph {
    let mut graph = design(
        "VecAdd",
        &[("A", logic_area(100, 200)), ("B", logic_area(50, 60))],
    );
    connect(&mut graph, fifo, ("A", "out"), ("B", "in"), 32, 2);
    graph.validate().expect("vadd graph");
    graph
}

/// Each (child port, top port, bank) binding describes both the task graph
/// and the corresponding bus. Repeating a reader invokes it again.
pub type ReaderCall<const N: usize> = (&'static str, [(&'static str, String, &'static str); N]);

pub fn readers<const N: usize>(
    area: Area,
    calls: impl IntoIterator<Item = ReaderCall<N>>,
) -> (TaskGraph, Vec<MemoryInterface>) {
    let port = |name: &str| tasks::port(name, ArgCategory::Mmap, "int*", 32);
    let mut graph = design("Top", &[]);
    let mut memory = Vec::new();
    for (name, bindings) in calls {
        graph.tasks.entry(name.into()).or_insert_with(|| {
            let mut leaf = task(name, TaskLevel::Lower, area);
            leaf.ports
                .extend(bindings.iter().map(|(child, ..)| port(child)));
            leaf
        });
        let top = graph.tasks.get_mut("Top").unwrap();
        let instances = top.tasks.entry(name.into()).or_default();
        let mut reader = call();
        for (child, parent, bank) in bindings {
            top.ports.push(port(&parent));
            reader
                .args
                .insert(child.into(), Arg::named(&parent, ArgCategory::Mmap));
            memory.push(MemoryInterface {
                endpoint: AxiEndpoint {
                    instance: reader.canonical_name(name, instances.len()).into_owned(),
                    port: child.into(),
                    top_port: parent,
                },
                bank: bank.parse().unwrap(),
                ..mmap_interface()
            });
        }
        instances.push(reader);
    }
    graph.validate().expect("memory graph");
    (graph, memory)
}

pub fn mmap_graph() -> TaskGraph {
    readers(
        logic_area(10, 20),
        [("Reader", [("data", "mem".into(), "HBM[0]")])],
    )
    .0
}

/// Physical widths follow the AXI channel order AR, R, AW, W, B.
pub fn hbm(
    instance: &str,
    port: &str,
    index: u32,
    [read_address, read_data, write_address, write_data, write_response]: [u32; 5],
) -> MemoryInterface {
    MemoryInterface {
        endpoint: AxiEndpoint {
            instance: instance.into(),
            port: port.into(),
            top_port: "mem".to_string(),
        },
        bank: MemoryBank::Hbm { index },
        channel_widths: AxiChannelWidths {
            read_address,
            read_data,
            write_address,
            write_data,
            write_response,
        },
        bridge_instance: None,
    }
}

pub fn mmap_interface() -> MemoryInterface {
    hbm("Reader_0", "data", 0, [80, 38, 80, 39, 5])
}

pub fn async_mmap_graph(instance_name: &str) -> TaskGraph {
    let mut graph = mmap_graph();
    let top = graph.tasks.get_mut("Top").unwrap();
    let reader = &mut top.tasks.get_mut("Reader").unwrap()[0];
    reader.name = Some(instance_name.into());
    reader.args.get_mut("data").unwrap().cat = ArgCategory::AsyncMmap;
    graph.tasks.get_mut("Reader").unwrap().ports[0].cat = ArgCategory::AsyncMmap;
    graph.validate().expect("async mmap graph");
    graph
}

pub fn async_mmap_interface(instance: &str, read: bool, write: bool) -> MemoryInterface {
    let mut interface = mmap_interface();
    interface.endpoint.instance = instance.into();
    interface.bridge_instance = Some(async_mmap_bridge_instance_name("mem"));
    let widths = &mut interface.channel_widths;
    if !read {
        widths.read_address = 0;
        widths.read_data = 0;
    }
    if !write {
        widths.write_address = 0;
        widths.write_data = 0;
        widths.write_response = 0;
    }
    interface
}

pub fn distributed_control_graph() -> TaskGraph {
    let count = |name| typed_port("scalar", name, "unsigned", 32);
    let mode = typed_port("scalar", "mode", "char", 8);
    let mem = |name| typed_port("mmap", name, "int*", 32);
    task_graph(
        "Top",
        Target::XilinxVitis,
        serde_json::json!({
            "Top": {"level": "upper", "ports": [count("n"), mode, mem("mem")], "tasks": {
                "Worker": [{"name": "worker#0", "args": {
                    "count": arg("n", "scalar"), "data": arg("mem", "mmap")
                }}],
                "Ticker": [{"name": "ticker[1]", "args": {"mode": arg("mode", "scalar")}, "step": -1}]
            }},
            "Worker": {"level": "lower", "ports": [count("count"), mem("data")]},
            "Ticker": {"level": "lower", "ports": [mode]}
        }),
    )
}

pub fn control_memory_interface() -> MemoryInterface {
    let mut interface = mmap_interface();
    interface.endpoint.instance = "worker#0".into();
    interface
}

/// Parallel FIFOs between two leaves. Use distinct port and channel names
/// so an endpoint lookup must follow its argument binding.
pub fn stream_graph(
    streams: impl IntoIterator<Item = (String, u32)>,
    depth: u32,
    producer: Area,
    consumer: Area,
) -> FloorGraph {
    let mut graph = design("Top", &[("Producer", producer), ("Consumer", consumer)]);
    for (index, (link, width)) in streams.into_iter().enumerate() {
        let port = format!("p{index}");
        connect(
            &mut graph,
            &link,
            ("Producer", &port),
            ("Consumer", &port),
            width,
            depth,
        );
    }
    graph.validate().expect("stream graph");
    let flat = tapa_ir::flatten(&graph).expect("flatten streams");
    FloorGraph::build(&flat).expect("floor graph")
}

/// Recover names and unpipelined depths for stream-only assertions.
pub fn stream_nets(graph: &FloorGraph) -> impl Iterator<Item = (&str, u32, &DirectedNet)> {
    graph.nets.iter().filter_map(|net| match net.kind {
        NetKind::Stream { storage, depth } => {
            Some((graph.co_located[storage].name.as_str(), depth, net))
        }
        NetKind::Axi { .. } | NetKind::Control { .. } => None,
    })
}
