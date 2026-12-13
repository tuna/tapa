//! The placement graph built from a flattened task graph.

mod build;
#[cfg(test)]
pub(crate) mod fixtures;
pub mod floor_graph;
mod query;
mod validate;

// The public graph types keep their `graph::floor_graph` home; the
// build/validate/query split is internal.
pub use floor_graph::{
    AxiNet, ControlInterface, ControlNet, FloorGraph, GraphError, MemoryInterface, PlacementEdge,
    Stream, Vertex,
};

/// Resolve canonical names and endpoint indices identically for graph
/// construction, memory binding and generated RTL name validation.
fn child_instance(
    (definition, index, instance): tapa_ir::task::Invocation<'_>,
) -> (&str, String, u32, &tapa_ir::TaskInstance) {
    (
        definition,
        instance.canonical_name(definition, index).into_owned(),
        u32::try_from(index).expect("instance count fits u32"),
        instance,
    )
}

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
