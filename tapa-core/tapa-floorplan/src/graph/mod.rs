//! The placement graph built from a flattened task graph.

mod build;
#[cfg(test)]
pub(crate) mod fixtures;
pub mod floor_graph;
mod query;
mod validate;

pub(crate) use build::{build_with_scopes, BankPlacement};

// The public graph types keep their `graph::floor_graph` home; the
// build/validate/query split is internal.
pub use floor_graph::{
    AxiNet, ControlInterface, ControlNet, FloorGraph, GraphError, MemoryInterface, PlacementEdge,
    Stream, Vertex,
};

/// The control routes in placement order. A detached task never reports
/// completion, so it has neither a return net nor a pipeline of that name.
fn control_channels(
    instance: &tapa_ir::TaskInstance,
) -> impl Iterator<Item = tapa_ir::ControlChannel> {
    use tapa_ir::ControlChannel::{Completion, Launch, Reset};
    [Launch, Reset]
        .into_iter()
        .chain((instance.step >= 0).then_some(Completion))
}
