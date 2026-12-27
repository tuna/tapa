//! RTL code generation from the TAPA topology model: Verilog fragments are
//! built with the `tapa-rtl` builder API and existing HLS modules are
//! modified through the hybrid mutation API.

mod artifact;
pub mod error;
mod instance_signals;
mod passes;
mod state;
pub mod support_assets;
mod template;

pub use artifact::ArtifactManifest;
pub use passes::m_axi;
pub use state::{rtl_state, Interfaces};

use tapa_ir::{task::TaskLevel, Design, FloorplanResult, SynthTarget, Target};

use crate::error::CodegenError;
use crate::rtl_state::TopologyWithRtl;

fn task_target(graph: &Design, task: &str) -> Target {
    if task == graph.top {
        graph.target
    } else {
        Target::XilinxHls
    }
}

fn stream_wire_width(name: &str, width: u32) -> Result<u32, CodegenError> {
    tapa_protocol::stream_data_wire_width(width).ok_or_else(|| CodegenError::StreamWidthOverflow {
        name: name.to_owned(),
        width,
    })
}

/// Render an ordered RTL tree from the original HLS interfaces.
///
/// A supplied floorplan selects the pipelined implementation for this render.
/// Custom shells participate in wiring just like HLS modules and ship as
/// both templates and placeholders. Each render owns its temporary headers,
/// so a parent always sees the same interface, independent of task order.
pub fn render_rtl(
    state: &TopologyWithRtl<impl std::borrow::Borrow<Design>>,
    candidate: Option<&FloorplanResult>,
) -> Result<ArtifactManifest, CodegenError> {
    let mut artifacts = ArtifactManifest::new();
    let graph = state.data_design();
    template::check_bindings(graph)?;
    let mut shells = Vec::new();
    let mut signatures = std::collections::BTreeMap::new();
    for (name, task) in &graph.tasks {
        // Check wire shapes before building custom RTL shells.
        for port in tapa_ir::port::kernel_ports(&task.ports) {
            if !port.cat.is_stream() {
                port.cat
                    .check_async_mmap_width(name, &port.name, port.width)
                    .map_err(CodegenError::InvalidMmapConnection)?;
                continue;
            }
            let width = if task_target(graph, name) != Target::XilinxHls && port.ring.is_none() {
                tapa_protocol::axis_data_width(port.width)
            } else {
                tapa_protocol::stream_data_wire_width(port.width)
            };
            if width.is_none() {
                return Err(CodegenError::StreamWidthOverflow {
                    name: format!("{name}.{}", port.name),
                    width: port.width,
                });
            }
        }
        if task.synth == SynthTarget::Ignore {
            let shell = template::task_shell(name, task)?;
            artifacts.add_template(name, shell.emit()?)?;
            shells.push((name.as_str(), shell.inner));
        } else if task.level == TaskLevel::Upper
            && !(name == &graph.top && state.top_instantiates_control_s_axi())
        {
            let Some(module) = state.module_map.get(name) else {
                continue;
            };
            // Partial headers need not enumerate every channel of a sparse hmap.
            let addresses: u64 = task
                .ports
                .iter()
                .filter(|p| p.cat.is_mmap_like())
                .map(|p| u64::from(p.kernel_arg_count()))
                .sum();
            if addresses > 0 && addresses <= module.ports.len() as u64 {
                let controls = task.control_names(task_target(graph, name));
                signatures.insert(name.as_str(), state::control_inputs(task, &controls));
            }
        }
    }
    let mut interfaces = state.with_inputs(graph, candidate, |name| {
        signatures.get(name).map(Vec::as_slice)
    });
    for (name, rtl) in &shells {
        interfaces.insert(name, rtl, None);
    }
    let mut views = graph.indexed_view_frames();
    for (name, connections) in interfaces.plan_mmaps(graph.tasks.keys().map(String::as_str))? {
        let task = &graph.tasks[name];
        if task.synth == SynthTarget::Ignore || task.level != TaskLevel::Upper {
            continue;
        }
        passes::instrument_task(&interfaces, &mut artifacts, name, connections, &mut views)?;
    }
    Ok(artifacts)
}

#[cfg(test)]
#[path = "../tests/common/graph.rs"]
mod fixture;
#[cfg(test)]
#[path = "../tests/common/rtl.rs"]
mod rtl_fixture;
