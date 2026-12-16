//! Model-fingerprint instrumentation for the floorplan formulations.
//!
//! [`fingerprint_plan_models_json`] runs the ordinary [`plan_with_inputs`]
//! flow with CBC. It records placement and routing separately and writes
//! every model and solve outcome to one canonical JSON document.
//! `tests/golden_model_fingerprints.rs` compares it against
//! `tapa-core/testdata/floorplan-model-fingerprints.json`. Re-recording
//! (`TAPA_BLESS_MODELS=1`) requires deliberate review outside refactors.
//!
//! [`plan_with_inputs`]: super::plan_with_inputs

use tapa_ir::WorkState;

use super::{prepare_plan, PlanInputs, PlanOptions};
use crate::error::PlanError;
use crate::solver::fingerprint::{RecordingSolver, SolveFingerprint};
use crate::solver::CbcSolver;

#[derive(serde::Serialize)]
struct Document {
    fixture: &'static str,
    regen: &'static str,
    scope: &'static str,
    models: Vec<SolveFingerprint>,
}

/// Run the plan for `state`/`inputs`, fingerprinting every model the
/// placement and routing formulations hand to CBC, and render the canonical
/// fingerprint document (with a trailing newline, matching the fixture
/// file byte for byte).
#[doc(hidden)]
pub fn fingerprint_plan_models_json(
    state: &WorkState,
    options: &PlanOptions,
    inputs: &PlanInputs,
) -> Result<String, PlanError> {
    let placement_solver = CbcSolver::new();
    let routing_solver = CbcSolver::new();
    let placement = RecordingSolver::new(&placement_solver, Some("partition"));
    let routing = RecordingSolver::new(&routing_solver, Some("routing"));
    prepare_plan(state, *options, inputs, &|_| None)?.solve(&placement, &routing)?;
    let mut models = placement.into_records();
    models.extend(routing.into_records());
    let document = Document {
        fixture: "tapa-floorplan model fingerprints for the golden vadd-floorplanned design",
        regen: "TAPA_BLESS_MODELS=1 cargo test -p tapa-floorplan --test golden_model_fingerprints",
        scope: "every LpModel the two formulations hand to the solver, in solve order, recorded through RecordingSolver over the real CBC backend",
        models,
    };
    let mut rendered =
        serde_json::to_string_pretty(&document).expect("model fingerprints serialize");
    rendered.push('\n');
    Ok(rendered)
}
