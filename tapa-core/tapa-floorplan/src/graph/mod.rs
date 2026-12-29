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

/// A bound frame view places storage even if the flattened top omits
/// its external stream declaration. A plain passthrough places none.
pub(crate) fn stream_keys(top: &tapa_ir::Task) -> impl Iterator<Item = &str> {
    let frames = top
        .arguments()
        .filter_map(|(_, _, arg)| arg.name().filter(|_| arg.cat.is_frames()))
        .filter(|name| !top.fifos.contains_key(*name));
    top.fifos.keys().map(String::as_str).chain(frames)
}
