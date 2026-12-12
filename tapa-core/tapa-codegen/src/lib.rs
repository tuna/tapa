//! RTL code generation from the TAPA topology model: Verilog fragments are
//! built with the `tapa-rtl` builder API and existing HLS modules are
//! modified through the hybrid mutation API.

mod artifact;
mod emit;
pub mod error;
mod instance_signals;
mod passes;
mod program;
mod state;
pub mod support_assets;
mod template;

pub use artifact::ArtifactManifest;
pub use passes::m_axi;
pub use state::rtl_state;

use tapa_ir::{task::TaskLevel, ArgCategory, Design, SynthTarget, Target};

use crate::error::CodegenError;
use crate::passes::{DesignPassCtx, TaskStageInputs};
use crate::rtl_state::TopologyWithRtl;

fn uses_axis(graph: &Design, task: &str) -> bool {
    task == graph.top && matches!(graph.target, Target::XilinxVitis | Target::XilinxSlash)
}

fn stream_wire_width(name: &str, width: u32) -> Result<u32, CodegenError> {
    tapa_protocol::stream_data_wire_width(width).ok_or_else(|| CodegenError::StreamWidthOverflow {
        name: name.to_owned(),
        width,
    })
}

/// Run the full RTL codegen pipeline and return
/// the complete [`ArtifactManifest`].
///
/// Per-task inputs are staged (and validated) before any mutation pass
/// runs; the file maps on `state` then hold the modified modules and
/// auxiliary files. The manifest is assembled from those maps plus the
/// embedded support assets — the codegen charter's output type, whose
/// packaging (CLI, golden harness) is a copy operation. The `state` file
/// maps remain public; consumers must not re-derive the shipped
/// set from them.
pub fn generate_rtl(state: &mut TopologyWithRtl) -> Result<ArtifactManifest, CodegenError> {
    let graph = state.data_design();
    let mut shells = Vec::new();
    for (name, task) in &graph.tasks {
        // Check wire shapes before building custom RTL shells or mutating HLS modules.
        for port in &task.ports {
            let width = match port.cat {
                cat if cat.is_stream() && uses_axis(graph, name) && port.ring.is_none() => {
                    tapa_protocol::axis_data_width(port.width)
                }
                cat if cat.is_stream() || cat == ArgCategory::AsyncMmap => {
                    tapa_protocol::stream_data_wire_width(port.width)
                }
                _ => continue,
            };
            if width.is_none() {
                return Err(CodegenError::StreamWidthOverflow {
                    name: format!("{name}.{}", port.name),
                    width: port.width,
                });
            }
        }
        if task.synth == SynthTarget::Ignore {
            shells.push((name.clone(), template::task_shell(name, task)?));
        }
    }
    // Every ignored child needs its authoritative header for connection planning.
    state.module_map.extend(shells);

    let graph = state.data_design();
    let mut stages = Vec::new();
    for (name, connections) in state.plan_mmaps(graph.tasks.keys().map(String::as_str))? {
        let task = &graph.tasks[name];
        if task.synth == SynthTarget::Ignore || task.level != TaskLevel::Upper {
            continue;
        }
        let inputs = TaskStageInputs::prepare(state, name, connections)?;
        stages.push((name.to_owned(), inputs));
    }
    let mut ctx = DesignPassCtx::new(state);
    for (name, inputs) in stages {
        passes::instrument_task(&mut ctx, &name, &inputs)?;
    }
    emit::collect_outputs(&mut ctx)?;

    Ok(ArtifactManifest::collect(state))
}

/// Test-only: parse a [`tapa_ir::Design`] from fixture JSON.
#[cfg(test)]
pub(crate) fn design_from_fixture_json(value: serde_json::Value) -> tapa_ir::Design {
    serde_json::from_value(value).expect("valid design fixture JSON")
}
