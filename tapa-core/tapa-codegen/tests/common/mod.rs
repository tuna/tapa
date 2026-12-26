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

pub mod graph;
pub mod run_manifest;
pub mod verilator;

use tapa_rtl::VerilogModule;

/// Run an Icarus testbench against the shipped support RTL when installed.
pub fn run_iverilog(name: &str, bench: &str) {
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tb.sv"), bench).unwrap();
    let build = Command::new("iverilog")
        .current_dir(dir.path())
        .args(["-g2012", "-s", "tb", "-o", "sim", "tb.sv"])
        .args(verilator::stage_assets(dir.path()))
        .status();
    if matches!(&build, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        eprintln!("skipping four-state {name} test, iverilog not found on PATH");
        return;
    }
    assert!(build.unwrap().success(), "{name} compilation failed");
    let run = Command::new("vvp")
        .current_dir(dir.path())
        .arg("sim")
        .status()
        .expect("run vvp");
    assert!(run.success(), "{name} simulation failed");
}

/// Helper: parse a minimal Verilog module source.
pub fn parse_module(src: &str) -> VerilogModule {
    VerilogModule::parse(src).expect("valid Verilog")
}

pub fn empty_floorplan(grid: (u32, u32)) -> tapa_ir::FloorplanResult {
    use std::collections::BTreeMap;
    tapa_ir::FloorplanResult {
        device: "u280".into(),
        grid,
        regions: BTreeMap::new(),
        routes: Vec::new(),
        slot_usage: BTreeMap::new(),
    }
}

/// Global controller in the first slot, leaves and their controllers in
/// the second. Joined leaves return Completion, including those whose
/// enclosing scope is detached.
pub fn control_floorplan(
    [global, leaf]: [tapa_ir::floorplan::Slot; 2],
    scheme: tapa_ir::PipelineScheme,
    children: &[(&str, bool)],
) -> tapa_ir::FloorplanResult {
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name,
        ControlChannel::{Completion, Launch, Reset},
        Coor, PipelineRoute, PipelineScheme, RoutedChannel,
    };
    let central = Coor::slot(global.0, global.1);
    let remote = Coor::slot(leaf.0, leaf.1);
    let mut plan = empty_floorplan((2, 1));
    plan.regions
        .insert(global_controller_instance_name().into(), central);
    for &(instance, joined) in children {
        plan.regions.insert(instance.into(), remote);
        plan.regions
            .insert(local_controller_instance_name(instance), remote);
        for channel in [Launch, Reset]
            .into_iter()
            .chain(joined.then_some(Completion))
        {
            plan.routes.push(PipelineRoute {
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
    plan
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

/// Use the physical data pin's upper bound. Some stream fixtures
/// include the EOT bit while others carry only the payload.
pub fn stream_input(name: &str, msb: u32) -> String {
    format!(
        "input wire [{msb}:0] {name}_dout,\ninput wire {name}_empty_n,\noutput wire {name}_read"
    )
}

#[derive(Clone, Copy)]
pub enum WritePin {
    Reg,
    Wire,
    WireBeforeFull,
}

pub fn stream_output(name: &str, msb: u32, write: WritePin) -> String {
    let data = format!("output wire [{msb}:0] {name}_din");
    let full = format!("input wire {name}_full_n");
    match write {
        WritePin::Reg => format!("{data},\n{full},\noutput reg {name}_write"),
        WritePin::Wire => format!("{data},\n{full},\noutput wire {name}_write"),
        WritePin::WireBeforeFull => format!("{data},\noutput wire {name}_write,\n{full}"),
    }
}

/// A clock/reset-only HLS interface.
pub fn stub(name: &str) -> String {
    module_src(name, &[])
}
