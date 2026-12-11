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

use tapa_ir::{task::TaskLevel, SynthTarget};

use crate::error::CodegenError;
use crate::passes::{DesignPassCtx, TaskStageInputs};
use crate::rtl_state::TopologyWithRtl;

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
    let task_names: Vec<String> = state.data_design().tasks.keys().cloned().collect();

    passes::ignore_task_shells(&mut DesignPassCtx::new(state))?;

    for task_name in &task_names {
        let task = &state.data_design().tasks[task_name];
        if task.synth == SynthTarget::Ignore || task.level != TaskLevel::Upper {
            continue;
        }
        let inputs = TaskStageInputs::prepare(state, task_name)?;
        passes::instrument_task(&mut DesignPassCtx::new(state), task_name, &inputs)?;
    }

    emit::collect_outputs(&mut DesignPassCtx::new(state))?;

    Ok(ArtifactManifest::collect(state))
}

/// Test-only: parse a [`tapa_ir::Design`] from fixture JSON.
#[cfg(test)]
pub(crate) fn design_from_fixture_json(value: serde_json::Value) -> tapa_ir::Design {
    serde_json::from_value(value).expect("valid design fixture JSON")
}
