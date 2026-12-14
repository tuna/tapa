//! Private fixture vocabulary shared by the `tapa-codegen` integration
//! tests: parse one Verilog module and assemble a `tapa_ir::Design` from
//! the wire-schema JSON with repeated defaults filled in, so each test
//! only states what varies. [`run_manifest`] drives the full
//! `generate_rtl` pipeline for the behavior tests and hands back the
//! shipped `ArtifactManifest`.
//!
//! Each consumer declares `mod common;` at its target root; files under
//! `tests/common/` do not become integration targets of their own.

#![allow(
    dead_code,
    reason = "every consumer compiles the whole shared vocabulary but \
              asserts against only its own slice; the rest would read as \
              dead code in that target"
)]

pub mod run_manifest;
pub mod verilator;

use serde_json::{json, Value};
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_ir::Design;
use tapa_rtl::VerilogModule;

/// Helper: parse a minimal Verilog module source.
pub fn parse_module(src: &str) -> VerilogModule {
    VerilogModule::parse(src).expect("valid Verilog")
}

/// A fixture carries its graph key with its definition. Move both into
/// the wire schema together, as the frontend would.
pub fn design(top: &str, target: &str, tasks: impl IntoIterator<Item = (String, Value)>) -> Design {
    let mut graph = json!({"top": top, "target": target});
    graph["tasks"] = tasks.into_iter().collect();
    serde_json::from_value(graph).expect("valid design fixture JSON")
}

pub fn plain(name: &str, level: &str) -> (String, Value) {
    task(name, level, |_| {})
}

/// Set only the fields that differ from an HLS task with no ports or children.
pub fn task(name: &str, level: &str, f: impl FnOnce(&mut Value)) -> (String, Value) {
    let mut t = json!({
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
    f(&mut t);
    (name.into(), t)
}

/// Global controller in the first slot, leaves and their controllers in
/// the second. Joined leaves return Completion, including those whose
/// enclosing scope is detached.
pub fn control_floorplan(
    [global, leaf]: [tapa_ir::floorplan::Slot; 2],
    scheme: tapa_ir::PipelineScheme,
    children: &[(&str, bool)],
) -> tapa_ir::FloorplanResult {
    use std::collections::BTreeMap;
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name,
        ControlChannel::{Completion, Launch, Reset},
        Coor, FloorplanResult, PipelineRoute, PipelineScheme, RoutedChannel,
    };
    let central = Coor::slot(global.0, global.1);
    let remote = Coor::slot(leaf.0, leaf.1);
    let mut regions = BTreeMap::from([(global_controller_instance_name().into(), central)]);
    let mut routes = Vec::new();
    for &(instance, joined) in children {
        regions.insert(instance.into(), remote);
        regions.insert(local_controller_instance_name(instance), remote);
        for channel in [Launch, Reset]
            .into_iter()
            .chain(joined.then_some(Completion))
        {
            routes.push(PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: instance.into(),
                    channel,
                },
                route: if channel == Completion {
                    vec![leaf, global]
                } else {
                    vec![global, leaf]
                },
                scheme,
                reg_regions: if scheme == PipelineScheme::Double {
                    vec![global]
                } else {
                    Vec::new()
                },
            });
        }
    }
    FloorplanResult {
        device: "u280".into(),
        grid: (2, 1),
        regions,
        routes,
        slot_usage: BTreeMap::new(),
    }
}

// ── Shared module-source fixtures ───────────────────────────────────
//
/// The four control ports used by an `ap_ctrl_hs` task.
pub const HANDSHAKE: &str =
    "input wire ap_start, output wire ap_done, output wire ap_idle, output wire ap_ready";

/// An HLS interface with the common clock and reset, plus the listed ports.
pub fn module_src(name: &str, ports: &[&str]) -> String {
    let declarations = ["input wire ap_clk", "input wire ap_rst_n"]
        .into_iter()
        .chain(ports.iter().copied())
        .collect::<Vec<_>>()
        .join(",\n");
    format!("module {name}(\n{declarations}\n);\nendmodule")
}

/// A child with 1-bit AXI IDs on its `mmap` port
/// (`m_axi_mmap_{AR,AW,B,R}ID`): the narrow side of a parent-crossbar ID
/// width test.
pub fn narrow_axi_id_module_src(name: &str) -> String {
    module_src(
        name,
        &[
            "output wire m_axi_mmap_ARID",
            "output wire m_axi_mmap_AWID",
            "input wire m_axi_mmap_BID",
            "input wire m_axi_mmap_RID",
        ],
    )
}

/// A child with 2-bit AXI IDs on its `data` port
/// (`m_axi_data_{AR,AW,B,R}ID`): the wide side of a parent-crossbar ID
/// width test.
pub fn wide_axi_id_module_src(name: &str) -> String {
    module_src(
        name,
        &[
            "output wire [1:0] m_axi_data_ARID",
            "output wire [1:0] m_axi_data_AWID",
            "input wire [1:0] m_axi_data_BID",
            "input wire [1:0] m_axi_data_RID",
        ],
    )
}

/// A 32-bit streaming producer child (`out_data`), bound to `fifo_0`'s
/// producing side in the shared producer/consumer fixtures.
pub fn stream_producer_module_src(name: &str) -> String {
    module_src(
        name,
        &[
            "output wire [31:0] out_data_din",
            "output wire out_data_write",
            "input wire out_data_full_n",
        ],
    )
}

/// The matching 32-bit streaming consumer child (`in_data`).
pub fn stream_consumer_module_src(name: &str) -> String {
    module_src(
        name,
        &[
            "input wire [31:0] in_data_dout",
            "input wire in_data_empty_n",
            "output wire in_data_read",
        ],
    )
}

/// Attach just the clock and reset to each task in `names`.
pub fn attach_basic_modules(state: &mut TopologyWithRtl, names: &[&str]) {
    for name in names {
        state
            .attach_module(name, parse_module(&module_src(name, &[])))
            .unwrap();
    }
}
