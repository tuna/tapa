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
    ControlInterface, DirectedNet, FloorGraph, GraphError, MemoryInterface, NetKind, PlacementEdge,
    Vertex,
};

/// A bound frame view requires a bank even when the flattened top omits
/// the external FIFO declaration. An ordinary frame annotation does not.
pub(crate) fn frame_views(call: &tapa_ir::TaskInstance) -> impl Iterator<Item = &str> {
    call.args
        .values()
        .filter_map(|arg| arg.name().filter(|_| arg.cat.is_frames()))
}
