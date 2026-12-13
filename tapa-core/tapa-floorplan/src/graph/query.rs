//! Placement graph accessors, region materialization and constructors.

use std::collections::{BTreeMap, BTreeSet};

use tapa_ir::transforms::FlatProjection;
#[cfg(test)]
use tapa_ir::TaskGraph;
use tapa_ir::{Coor, MemoryBank};

use super::build::build_with_scopes;
use crate::graph::floor_graph::{
    AxiNet, ControlInterface, ControlNet, FloorGraph, GraphError, MemoryInterface, PlacementEdge,
    Stream, Vertex,
};

impl FloorGraph {
    /// All placeable task-rooted clusters, in creation order.
    #[must_use]
    pub fn vertices(&self) -> &[Vertex] {
        &self.vertices
    }

    /// Width-summed, unordered task-pair edges used by placement.
    #[must_use]
    pub fn placement_edges(&self) -> &[PlacementEdge] {
        &self.placement_edges
    }

    /// Directed, named FIFO streams used by routing and code generation.
    #[must_use]
    pub fn streams(&self) -> &[Stream] {
        &self.streams
    }

    /// Directed external-memory channels used by routing and code generation.
    #[must_use]
    pub fn axi_nets(&self) -> &[AxiNet] {
        &self.axi_nets
    }

    /// Directed distributed-control channels used by routing and codegen.
    #[must_use]
    pub fn control_nets(&self) -> &[ControlNet] {
        &self.control_nets
    }

    /// The vertex at `index`.
    #[must_use]
    pub fn vertex(&self, index: usize) -> &Vertex {
        &self.vertices[index]
    }

    /// The index of the placeable task cluster named `name`.
    ///
    /// Co-located FIFO aliases are deliberately absent: placement constraints
    /// target their host task rather than creating a second placement degree
    /// of freedom.
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.index.get(name).copied()
    }

    /// Add the real FIFO/relay instance names to an atomic placement.
    ///
    /// FIFO area is already included in the host vertex, so this only expands
    /// the name-to-region view consumed by XDC/codegen; it does not alter slot
    /// utilization.
    pub(crate) fn materialize_co_locations(
        &self,
        regions: &mut BTreeMap<String, Coor>,
    ) -> Result<(), GraphError> {
        for instance in &self.co_located {
            let host = &self.vertices[instance.host].name;
            let region =
                regions
                    .get(host)
                    .copied()
                    .ok_or_else(|| GraphError::MissingHostRegion {
                        instance: instance.name.clone(),
                        host: host.clone(),
                    })?;
            if let Some(other) = instance.apart_from {
                if regions.get(&self.vertices[other].name) == Some(&region) {
                    continue; // one channel in one slot: no half
                }
            }
            // Build-time name validation should make this unreachable, but
            // never silently overwrite another object's placement.
            if let Some(existing) = regions.get(&instance.name) {
                return Err(GraphError::NameConflict {
                    name: instance.name.clone(),
                    first: format!("the instance already placed in `{existing}`"),
                    second: format!("co-located alias of host `{host}`"),
                });
            }
            regions.insert(instance.name.clone(), region);
        }
        Ok(())
    }

    /// Remove transient external terminals before publishing placement data.
    pub(crate) fn remove_transient_regions(&self, regions: &mut BTreeMap<String, Coor>) {
        regions.retain(|name, _| {
            self.index
                .get(name)
                .is_none_or(|&vertex| self.vertices[vertex].materialize)
        });
    }
    /// Build the placement graph from an already-*flattened* graph (every leaf
    /// instance directly under the top task).
    #[cfg(test)]
    pub(crate) fn build(flat: &TaskGraph) -> Result<Self, GraphError> {
        Self::build_with_memory(flat, &[])
    }

    /// Build the placement graph with exact direct-M_AXI bank endpoints.
    #[cfg(test)]
    pub(crate) fn build_with_memory(
        flat: &TaskGraph,
        memory: &[MemoryInterface],
    ) -> Result<Self, GraphError> {
        Self::build_with_interfaces(flat, memory, None, None)
    }

    /// Build the placement graph with optional distributed-control metadata.
    #[cfg(test)]
    pub(crate) fn build_with_interfaces(
        flat: &TaskGraph,
        memory: &[MemoryInterface],
        control: Option<ControlInterface>,
        global_anchor: Option<&str>,
    ) -> Result<Self, GraphError> {
        build_with_scopes(flat, memory, &BTreeSet::new(), control, global_anchor, None)
    }

    /// Build from the shared physical projection, retaining original upper
    /// controllers as aliases of the existing global placement vertex.
    /// Interfaces bound to a bank in `noc` reach it through the hard NoC
    /// and get no terminal.
    pub(crate) fn build_with_projection(
        projection: &FlatProjection,
        memory: &[MemoryInterface],
        noc: &BTreeSet<MemoryBank>,
        control: Option<ControlInterface>,
        global_anchor: Option<&str>,
    ) -> Result<Self, GraphError> {
        build_with_scopes(
            &projection.flat,
            memory,
            noc,
            control,
            global_anchor,
            Some(projection),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::fixtures::*;
    use crate::graph::floor_graph::CONTROL_S_AXI_INSTANCE;
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name, Area, AxiChannel,
        ControlChannel,
    };

    #[test]
    fn distributed_control_tracks_exact_widths_and_autorun_inventory() {
        let flat = tapa_ir::flatten(&distributed_control_graph()).expect("flatten");
        let graph = FloorGraph::build_with_interfaces(
            &flat,
            &[control_memory_interface()],
            Some(ControlInterface {
                has_s_axi_control: true,
            }),
            Some("S_AXI_CONTROL"),
        )
        .expect("build control graph");

        let global = graph
            .index_of(global_controller_instance_name())
            .expect("global controller");
        assert_eq!(graph.vertex(global).area, Area::default());
        assert_eq!(
            graph.vertex(global).required_tag.as_deref(),
            Some("S_AXI_CONTROL")
        );
        let worker = graph.index_of("worker#0").expect("worker");
        let ticker = graph.index_of("ticker[1]").expect("ticker");
        let channels = graph
            .control_nets()
            .iter()
            .map(|net| {
                (
                    net.instance.as_str(),
                    net.channel,
                    net.src,
                    net.dst,
                    net.width,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            channels,
            [
                ("ticker[1]", ControlChannel::Launch, global, ticker, 9),
                ("ticker[1]", ControlChannel::Reset, global, ticker, 1),
                ("worker#0", ControlChannel::Launch, global, worker, 98),
                ("worker#0", ControlChannel::Reset, global, worker, 1),
                ("worker#0", ControlChannel::Completion, worker, global, 1),
            ]
        );

        let mut regions = BTreeMap::from([
            (graph.vertex(global).name.clone(), Coor::slot(1, 1)),
            (graph.vertex(worker).name.clone(), Coor::slot(0, 0)),
            (graph.vertex(ticker).name.clone(), Coor::slot(0, 1)),
        ]);
        graph
            .materialize_co_locations(&mut regions)
            .expect("materialize controllers");
        assert_eq!(
            regions[CONTROL_S_AXI_INSTANCE],
            regions[&graph.vertex(global).name]
        );
        assert_eq!(
            regions[&local_controller_instance_name("worker#0")],
            regions["worker#0"]
        );
        assert_eq!(
            regions[&local_controller_instance_name("ticker[1]")],
            regions["ticker[1]"]
        );

        let worker_edge = graph
            .placement_edges()
            .iter()
            .find(|edge| (edge.src, edge.dst) == (global.min(worker), global.max(worker)))
            .expect("worker control edge");
        assert_eq!(worker_edge.width, 100, "98 launch + reset + completion");
        let ticker_edge = graph
            .placement_edges()
            .iter()
            .find(|edge| (edge.src, edge.dst) == (global.min(ticker), global.max(ticker)))
            .expect("ticker control edge");
        assert_eq!(ticker_edge.width, 10, "9 launch + reset, no completion");
    }

    #[test]
    fn disabled_control_keeps_the_baseline_graph_unchanged() {
        let flat = tapa_ir::flatten(&vadd_graph()).expect("flatten");
        let baseline = FloorGraph::build(&flat).expect("baseline");
        let explicit = FloorGraph::build_with_interfaces(&flat, &[], None, None)
            .expect("explicit disabled graph");
        assert_eq!(baseline.vertices, explicit.vertices);
        assert_eq!(baseline.placement_edges, explicit.placement_edges);
        assert_eq!(baseline.streams, explicit.streams);
        assert_eq!(baseline.axi_nets, explicit.axi_nets);
        assert!(baseline.control_nets().is_empty());
        assert!(explicit.control_nets().is_empty());
    }

    #[test]
    fn enabled_control_is_a_noop_without_child_instances() {
        let design = TaskGraph::from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "Leaf", "target": "xilinx-hls",
                "tasks": {"Leaf": {
                    "readable_name":"Leaf","srcs": ["Leaf.cpp"], "include_dirs": [], "defines": [],"level":"lower","synth":"hls",
                    "ports":[],"tasks":{},"fifos":{}
                }}
            }"#,
        )
        .expect("parse leaf top");
        let graph = FloorGraph::build_with_interfaces(
            &design,
            &[],
            Some(ControlInterface {
                has_s_axi_control: true,
            }),
            Some("S_AXI_CONTROL"),
        )
        .expect("empty control topology");
        assert!(graph.vertices().is_empty());
        assert!(graph.control_nets().is_empty());
        assert!(graph.index_of(global_controller_instance_name()).is_none());
    }

    #[test]
    fn build_clusters_fifo_at_consumer_and_routes_the_logical_stream() {
        let flat = tapa_ir::flatten(&vadd_graph()).expect("flatten");
        let graph = FloorGraph::build(&flat).expect("build floor graph");

        // FIFO storage is part of the destination cluster, not an independently
        // placeable waypoint.
        assert_eq!(graph.vertices().len(), 2, "only A and B are placeable");
        let a = graph.index_of("A_0").expect("A_0 vertex");
        let b = graph.index_of("B_0").expect("B_0 vertex");
        assert!(graph.index_of("fifo_VecAdd").is_none());

        assert_eq!(
            graph.vertex(a).area,
            Area {
                lut: 100,
                ff: 200,
                ..Area::default()
            }
        );
        assert_eq!(
            graph.vertex(b).area,
            Area {
                // 50/60 task area + 66/13 for registered-ready storage.
                lut: 116,
                ff: 73,
                ..Area::default()
            }
        );

        // Placement sees one physical stream bundle: 32 payload, eot,
        // write/valid, and full_n/ready. Routing retains its FIFO name and
        // direction.
        let placement_edges = graph.placement_edges();
        assert_eq!(placement_edges.len(), 1);
        assert_eq!(
            (
                placement_edges[0].src,
                placement_edges[0].dst,
                placement_edges[0].width
            ),
            (a.min(b), a.max(b), 35)
        );
        let streams = graph.streams();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].link, "fifo_VecAdd");
        assert_eq!(
            (streams[0].src, streams[0].dst, streams[0].width),
            (a, b, 35)
        );

        // Result/XDC still names and locates the actual FIFO/relay at the
        // destination that owns its area.
        let mut regions = BTreeMap::from([
            ("A_0".to_string(), Coor::slot(0, 0)),
            ("B_0".to_string(), Coor::slot(1, 0)),
        ]);
        graph
            .materialize_co_locations(&mut regions)
            .expect("materialize FIFO placement");
        assert_eq!(regions["fifo_VecAdd"], Coor::slot(1, 0));
    }

    #[test]
    fn placement_aggregates_parallel_streams_without_losing_routing_records() {
        let mut design = design("Top", &[("A", Area::default()), ("B", Area::default())]);
        connect(&mut design, "q32", ("A", "out32"), ("B", "in32"), 32, 2);
        connect(&mut design, "q64", ("A", "out64"), ("B", "in64"), 64, 2);
        connect(&mut design, "reply", ("B", "out8"), ("A", "in8"), 8, 2);
        design.validate().expect("parallel graph");
        let flat = tapa_ir::flatten(&design).expect("flatten parallel graph");
        let graph = FloorGraph::build(&flat).expect("build parallel graph");
        let a = graph.index_of("A_0").expect("A");
        let b = graph.index_of("B_0").expect("B");

        assert_eq!(graph.streams().len(), 3);
        assert!(graph.streams().iter().any(|stream| {
            stream.link == "reply_Top" && (stream.src, stream.dst, stream.width) == (b, a, 11)
        }));
        assert_eq!(
            graph.placement_edges(),
            [PlacementEdge {
                src: a.min(b),
                dst: a.max(b),
                width: 35 + 67 + 11,
                // A and B are indices 0 and 1, so A -> B is the forward
                // direction and the 8-bit reply comes back.
                forward_width: 35 + 67,
                reverse_width: 11,
            }]
        );
    }

    #[test]
    fn exact_memory_terminal_adds_five_directed_channels_but_is_not_published() {
        let flat = tapa_ir::flatten(&mmap_graph()).expect("flatten mmap graph");
        let graph = FloorGraph::build_with_memory(&flat, &[mmap_interface()]).expect("build");
        let task = graph.index_of("Reader_0").expect("reader");
        let bank = graph.index_of("__tapa_bank_hbm_0").expect("bank");

        assert_eq!(graph.vertices().len(), 2, "one task plus one terminal");
        assert_eq!(graph.axi_nets().len(), 5);
        for net in graph.axi_nets() {
            match net.channel {
                AxiChannel::ReadAddress | AxiChannel::WriteAddress | AxiChannel::WriteData => {
                    assert_eq!((net.src, net.dst), (task, bank));
                }
                AxiChannel::ReadData | AxiChannel::WriteResponse => {
                    assert_eq!((net.src, net.dst), (bank, task));
                }
            }
            assert_eq!(net.payload_width + 2, net.width);
        }
        assert_eq!(
            graph.placement_edges(),
            [PlacementEdge {
                src: task.min(bank),
                dst: task.max(bank),
                width: 80 + 38 + 80 + 39 + 5,
                // The task is index 0 and the bank terminal index 1: address
                // and write data run out, read data and the response come back.
                forward_width: 80 + 80 + 39,
                reverse_width: 38 + 5,
            }]
        );

        let mut regions = BTreeMap::from([
            ("Reader_0".to_string(), Coor::slot(1, 1)),
            ("__tapa_bank_hbm_0".to_string(), Coor::slot(0, 0)),
        ]);
        graph.remove_transient_regions(&mut regions);
        assert_eq!(
            regions,
            BTreeMap::from([("Reader_0".to_string(), Coor::slot(1, 1))])
        );
    }

    #[test]
    fn async_mmap_routes_only_enabled_group_and_co_locates_bridge() {
        for (read, write, expected_channels, expected_width) in
            [(true, false, 2, 80 + 38), (false, true, 3, 80 + 39 + 5)]
        {
            let flat = tapa_ir::flatten(&async_mmap_graph("Reader_0")).expect("flatten");
            let graph = FloorGraph::build_with_memory(
                &flat,
                &[async_mmap_interface("Reader_0", read, write)],
            )
            .expect("build async mmap graph");
            let task = graph.index_of("Reader_0").expect("reader");
            let bank = graph.index_of("__tapa_bank_hbm_0").expect("bank");

            assert_eq!(graph.axi_nets().len(), expected_channels);
            assert_eq!(graph.placement_edges()[0].width, expected_width);
            assert!(graph.axi_nets().iter().all(|net| match net.channel {
                AxiChannel::ReadAddress | AxiChannel::ReadData => read,
                AxiChannel::WriteAddress | AxiChannel::WriteData | AxiChannel::WriteResponse =>
                    write,
            }));

            let mut regions = BTreeMap::from([
                ("Reader_0".to_string(), Coor::slot(1, 1)),
                ("__tapa_bank_hbm_0".to_string(), Coor::slot(0, 0)),
            ]);
            graph
                .materialize_co_locations(&mut regions)
                .expect("materialize bridge placement");
            assert_eq!(regions["mem__m_axi"], regions["Reader_0"]);
            graph.remove_transient_regions(&mut regions);
            assert!(!regions.contains_key("__tapa_bank_hbm_0"));
            assert_eq!(regions.len(), 2, "task and bridge remain public");
            assert_eq!((task, bank), (0, 1));
        }
    }

    #[test]
    fn unused_async_mmap_has_bridge_but_no_terminal_or_nets() {
        let flat = tapa_ir::flatten(&async_mmap_graph("Reader_0")).expect("flatten");
        let graph =
            FloorGraph::build_with_memory(&flat, &[async_mmap_interface("Reader_0", false, false)])
                .expect("unused async mmap remains legal");

        assert_eq!(graph.vertices().len(), 1);
        assert!(graph.index_of("__tapa_bank_hbm_0").is_none());
        assert!(graph.axi_nets().is_empty());
        assert!(graph.placement_edges().is_empty());
        let mut regions = BTreeMap::from([("Reader_0".to_string(), Coor::slot(1, 1))]);
        graph
            .materialize_co_locations(&mut regions)
            .expect("materialize unused bridge");
        assert_eq!(regions["mem__m_axi"], Coor::slot(1, 1));
    }
}
