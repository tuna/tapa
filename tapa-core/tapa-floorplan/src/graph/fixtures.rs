//! Shared task graphs for graph construction, partitioning and routing tests.

use super::{FloorGraph, MemoryInterface};
use serde_json::json;
use std::collections::BTreeMap;
use tapa_ir::{
    async_mmap_bridge_instance_name, Area, Arg, ArgCategory, AxiChannelWidths, AxiEndpoint,
    EndpointRef, InterconnectDefinition, MemoryBank, Target, Task, TaskGraph, TaskInstance,
    TaskLevel,
};

/// One invocation per leaf, with empty argument and port lists.
pub fn design(top: &str, leaves: &[(&str, Area)]) -> TaskGraph {
    let task = |name: &str, level: TaskLevel, area: Area| -> Task {
        serde_json::from_value(json!({
            "readable_name": name, "srcs": [format!("{name}.cpp")], "include_dirs": [], "defines": [],
            "level": level, "synth": "hls", "self_area": area
        })).unwrap()
    };
    let mut root = task(top, TaskLevel::Upper, Area::default());
    let mut tasks = BTreeMap::new();
    for &(name, area) in leaves {
        tasks.insert(name.into(), task(name, TaskLevel::Lower, area));
        root.tasks.insert(
            name.into(),
            vec![TaskInstance {
                name: None,
                args: BTreeMap::new(),
                step: 0,
                position: 0,
            }],
        );
    }
    tasks.insert(top.into(), root);
    TaskGraph {
        schema_version: tapa_ir::graph::SCHEMA_VERSION,
        top: top.into(),
        target: Target::XilinxHls,
        cflags: vec![],
        tasks,
    }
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
        leaf.ports.push(
            serde_json::from_value(json!({
                "cat": cat, "name": port, "type": format!("ap_uint<{width}>"), "width": width
            }))
            .unwrap(),
        );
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

pub fn vadd_graph() -> TaskGraph {
    vadd_with_fifo("fifo")
}

pub fn vadd_with_fifo(fifo: &str) -> TaskGraph {
    let area = |lut, ff| Area {
        lut,
        ff,
        ..Area::default()
    };
    let mut graph = design("VecAdd", &[("A", area(100, 200)), ("B", area(50, 60))]);
    connect(&mut graph, fifo, ("A", "out"), ("B", "in"), 32, 2);
    graph.validate().expect("vadd graph");
    graph
}

pub fn mmap_graph() -> TaskGraph {
    TaskGraph::from_json(
        r#"{
            "schema_version": 4,
            "cflags": [], "top": "Top", "target": "xilinx-hls",
            "tasks": {
                "Top": {
                    "readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "upper", "synth": "hls",
                    "ports": [{"cat":"mmap","name":"mem","type":"int*","width":32}],
                    "tasks": {"Reader": [{"args":{"data":{"arg":"mem","cat":"mmap"}},"step":0}]},
                    "fifos": {}
                },
                "Reader": {
                    "readable_name": "Reader", "srcs": ["Reader.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                    "ports": [{"cat":"mmap","name":"data","type":"int*","width":32}],
                    "self_area": {"lut":10,"ff":20}
                }
            }
        }"#,
    )
    .expect("parse mmap graph")
}

pub fn mmap_interface() -> MemoryInterface {
    MemoryInterface {
        endpoint: AxiEndpoint {
            instance: "Reader_0".to_string(),
            port: "data".to_string(),
            top_port: "mem".to_string(),
        },
        bank: MemoryBank::Hbm { index: 0 },
        channel_widths: AxiChannelWidths {
            read_address: 80,
            read_data: 38,
            write_address: 80,
            write_data: 39,
            write_response: 5,
        },
        bridge_instance: None,
    }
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
    TaskGraph::from_json(
        r#"{
            "schema_version": 4,
            "cflags": [], "top": "Top", "target": "xilinx-vitis",
            "tasks": {
                "Top": {
                    "readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "upper", "synth": "hls",
                    "ports": [
                        {"cat":"scalar","name":"n","type":"unsigned","width":32},
                        {"cat":"scalar","name":"mode","type":"char","width":8},
                        {"cat":"mmap","name":"mem","type":"int*","width":32}
                    ],
                    "tasks": {
                        "Worker": [{"name":"worker#0","args":{
                            "count":{"arg":"n","cat":"scalar"},
                            "data":{"arg":"mem","cat":"mmap"}
                        },"step":0}],
                        "Ticker": [{"name":"ticker[1]","args":{
                            "mode":{"arg":"mode","cat":"scalar"}
                        },"step":-1}]
                    },
                    "fifos": {}
                },
                "Worker": {
                    "readable_name":"Worker","srcs": ["Worker.cpp"], "include_dirs": [], "defines": [],"level":"lower","synth":"hls",
                    "ports":[
                        {"cat":"scalar","name":"count","type":"unsigned","width":32},
                        {"cat":"mmap","name":"data","type":"int*","width":32}
                    ]
                },
                "Ticker": {
                    "readable_name":"Ticker","srcs": ["Ticker.cpp"], "include_dirs": [], "defines": [],"level":"lower","synth":"hls",
                    "ports":[{"cat":"scalar","name":"mode","type":"char","width":8}]
                }
            }
        }"#,
    )
    .expect("parse control graph")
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
