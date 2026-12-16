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
/// Failed generation leaves the source modules unchanged.
pub fn generate_rtl(state: &mut TopologyWithRtl) -> Result<ArtifactManifest, CodegenError> {
    let (artifacts, shells) = build_rtl(state, None)?;
    state.module_map.extend(shells);
    Ok(artifacts)
}

/// Render a complete RTL tree without changing the prepared design.
///
/// A candidate floorplan overrides the state's placement for this call.
/// Generated custom-RTL shells participate in wiring and the manifest as
/// in [`generate_rtl`], but are local to this generation.
pub fn render_rtl(
    state: &TopologyWithRtl<impl std::borrow::Borrow<Design>>,
    candidate: Option<&FloorplanResult>,
) -> Result<ArtifactManifest, CodegenError> {
    build_rtl(state, candidate).map(|(artifacts, _)| artifacts)
}

fn build_rtl(
    state: &TopologyWithRtl<impl std::borrow::Borrow<Design>>,
    candidate: Option<&FloorplanResult>,
) -> Result<(ArtifactManifest, state::ModuleTable), CodegenError> {
    let mut artifacts = ArtifactManifest::new();
    let physical = state.data_design().explicit_stream_bindings()?;
    let graph = physical.as_ref();
    let mut shells = state::ModuleTable::new();
    let mut signatures = std::collections::BTreeMap::new();
    for (name, task) in &graph.tasks {
        // Check wire shapes before building custom RTL shells.
        for port in &task.ports {
            if !port.cat.is_stream() {
                port.cat
                    .check_async_mmap_width(name, &port.name, port.width)
                    .map_err(CodegenError::InvalidMmapConnection)?;
                continue;
            }
            let width = if uses_axis(graph, name) && port.ring.is_none() {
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
            shells.insert(name.clone(), shell.inner.into());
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
                .map(|p| u64::from(p.kernel_arg_count(Target::XilinxHls)))
                .sum();
            if addresses > 0 && addresses <= module.ports.len() as u64 {
                let controls = tapa_ir::port::ControlNames::of_ports(&task.ports);
                signatures.insert(name.as_str(), state::control_inputs(task, &controls));
            }
        }
    }
    // Use the authoritative shell headers for planning, but publish them
    // only once every task has generated successfully.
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
        passes::instrument_task(&interfaces, &mut artifacts, name, &connections, &mut views)?;
    }
    Ok((artifacts, shells))
}

#[cfg(test)]
#[path = "../tests/common/graph.rs"]
mod fixture;
