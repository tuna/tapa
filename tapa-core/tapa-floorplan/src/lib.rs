//! Coarse-grained floorplanning and latency-insensitive pipeline planning for
//! TAPA dataflow designs on multi-die AMD FPGAs.
//!
//! The planner assigns each flattened task cluster to a physical *slot* on a
//! rows×cols grid (rows = SLRs) by solving a wire-crossing-minimizing ILP under
//! per-slot resource and per-boundary wire-capacity constraints, then plans
//! register pipelining for every channel that crosses a slot boundary. Internal
//! FIFO storage is charged to and co-located with its destination cluster.
//! Its output is a [`tapa_ir::FloorplanResult`], the plain-data contract
//! codegen consumes.
//!
//! Module map:
//! - [`aie`] — kernel placement on the AI Engine array, before ADF compilation.
//! - [`device`] — device model (`Area`/`Coor`/`Slot`/`Device`), embedded
//!   per-part JSON tables, and `part_num → Device` selection.
//! - `solver` — an `LpModel` + CPLEX-LP writer + `Solver` trait, with a
//!   backend that spawns the external `cbc` binary.
//! - `graph`/`partition` — the `FloorGraph` and the floorplan ILP.
//! - `route`/`pipeline` — inter-slot routing and the pipeline plan.
//! - `plan` — planner options and the prepare/solve/finish orchestration,
//!   including the exact-cap DSE policy; `error` maps subsystem failures into
//!   the public error enums.
//! - `xdc` — placement and timing XDC emission from a `FloorplanResult`.

pub mod aie;
pub mod device;
pub mod dse;
pub mod graph;
pub mod partition;
pub mod pipeline;
pub mod route;
pub mod solver;
pub mod xdc;

mod error;
mod plan;

pub use crate::error::{PlanError, RenderXdcError};
pub use crate::graph::{ControlInterface, MemoryInterface};
pub use crate::partition::PartitionStrategy;
pub use crate::plan::{
    plan_with_inputs, plan_with_stream_widths, render_xdc, render_xdc_with_top,
    ExactDseResourceCaps, PlanInputs, PlanOptions, PlanOptionsError,
};

/// An attached RTL interface can supply a nonzero FIFO data width including `EoT`.
/// A missing width falls back to the graph's declared payload and `EoT`.
pub type StreamDataWidth<'a> = dyn Fn(&tapa_ir::FifoBindings<'_>) -> Option<u32> + 'a;

/// Model-fingerprint instrumentation consumed by
/// `tests/golden_model_fingerprints.rs`; not a public contract.
#[doc(hidden)]
pub use crate::plan::fingerprint::fingerprint_plan_models_json;

/// Embedded device counts and coordinates fit exactly in `f64` solver
/// coefficients. For arbitrary devices, compare counts before converting
/// them to a reported utilization ratio.
pub(crate) trait ExactInt: Copy {
    /// The value widened to `f64`.
    fn as_f64(self) -> f64;
}

#[allow(
    clippy::cast_precision_loss,
    reason = "embedded counts fit in 53 bits, and utilization reports check integer capacity first"
)]
impl ExactInt for u64 {
    fn as_f64(self) -> f64 {
        self as f64
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "converted values are physical counts and grid coordinates far below 2^53"
)]
impl ExactInt for i64 {
    fn as_f64(self) -> f64 {
        self as f64
    }
}
