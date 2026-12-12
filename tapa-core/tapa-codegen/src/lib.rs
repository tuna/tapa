//! RTL code generation from the TAPA topology model: Verilog fragments are
//! built with the `tapa-rtl` builder API and existing HLS modules are
//! modified through the hybrid mutation API.

mod artifact;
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
use crate::passes::TaskStageInputs;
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
/// The returned manifest owns all generated files, including custom RTL
/// templates and embedded support assets. Packaging copies each entry to
/// its relative path. A conflicting filename fails generation.
///
/// Port-only shells are staged alongside the original HLS interfaces.
/// Each parent reads the same source headers independently of task order,
/// and repeated generation starts with fresh wiring and controllers.
pub fn generate_rtl(state: &mut TopologyWithRtl) -> Result<ArtifactManifest, CodegenError> {
    let mut artifacts = ArtifactManifest::new();
    let graph = state.data_design();
    let mut shells = Vec::new();
    for (name, task) in &graph.tasks {
        // Check wire shapes before building custom RTL shells.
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
            let shell = template::task_shell(name, task)?;
            artifacts.add_template(name, shell.emit()?)?;
            shells.push((name.clone(), shell.inner.into()));
        }
    }
    // Every ignored child needs its authoritative header for connection planning.
    state.module_map.extend(shells);

    let graph = state.data_design();
    for (name, connections) in state.plan_mmaps(graph.tasks.keys().map(String::as_str))? {
        let task = &graph.tasks[name];
        if task.synth == SynthTarget::Ignore || task.level != TaskLevel::Upper {
            continue;
        }
        let inputs = TaskStageInputs::prepare(state, name, connections)?;
        passes::instrument_task(state, &mut artifacts, name, &inputs)?;
    }
    Ok(artifacts)
}

/// Test-only: parse a [`tapa_ir::Design`] from fixture JSON.
#[cfg(test)]
pub(crate) fn design_from_fixture_json(value: serde_json::Value) -> tapa_ir::Design {
    serde_json::from_value(value).expect("valid design fixture JSON")
}
