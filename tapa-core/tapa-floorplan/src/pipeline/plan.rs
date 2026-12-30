//! Route cross-slot streams, AXI and control channels. Each [`PipelineRoute`]
//! records its Body cells in order. Head and Tail are separate.
//!
//! `Single` places one Body in each intermediate slot. `Double` uses both
//! ends of each hop. `SingleHDoubleV` adds both ends of every vertical hop
//! to `Single`, so a slot between two vertical hops holds three Body cells.

use std::collections::BTreeMap;

use tapa_ir::floorplan::{handshake_tail_depth, AXI_PIPELINE_DEPTH};
use tapa_ir::{Area, ControlChannel, PipelineRoute, PipelineScheme, RoutedChannel};

use crate::device::model::{Coor, Device, Resource};
use crate::graph::floor_graph::{
    fifo_area, stream_storage_area, DirectedNet, FloorGraph, NetKind, BLOCK_RAM_MIN_DEPTH,
};
#[cfg(test)]
use crate::partition::ilp::MAX_USAGE_LIMIT;
use crate::route::ilp::{route_nets, RegisterBudget, RouteError, RouteNet};
use crate::route::paths::{body_count, Cell};
use crate::solver::{SolveOpts, Solver};
use crate::ExactDseResourceCaps;

/// Why the pipeline plan could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// Routing the cross-slot nets failed.
    #[error(transparent)]
    Route(#[from] RouteError),
    /// A slot is outside the device model.
    #[error("region `{0}` is outside the device model")]
    BadRegion(String),
    /// Generated pipeline metadata violated an accounting invariant.
    #[error("cannot account for generated pipeline `{link}`: {detail}")]
    Accounting { link: String, detail: String },
    /// Realized pipeline resources exceed the placement retry envelope.
    #[error(
        "generated pipelines use {used} {resource} in {region}, exceeding the placement capacity limit of {limit}; try a lower --usage-limit, a lighter --pp-scheme, or another --partition-strategy"
    )]
    RealizedCapacity {
        region: String,
        resource: &'static str,
        used: u64,
        limit: u64,
    },
}

fn pipeline_reg_cells(path: &[Cell], scheme: PipelineScheme) -> Vec<Cell> {
    let counts = (0..path.len()).map(|i| usize::from(body_count(path, i, scheme)));
    let mut stages = Vec::with_capacity(counts.clone().sum());
    for (&cell, count) in path.iter().zip(counts) {
        stages.extend(std::iter::repeat_n(cell, count));
    }
    stages
}

impl DirectedNet {
    fn channel_count(&self) -> usize {
        1 + usize::from(self.kind == NetKind::LaunchReset)
    }

    /// Save the physical channel and, for Launch, a matching Reset path.
    fn channels(&self, graph: &FloorGraph) -> (RoutedChannel, Option<RoutedChannel>) {
        let control = |child: usize, channel| RoutedChannel::Control {
            instance: graph.vertices[child].name.clone(),
            channel,
        };
        let mut reset = None;
        let first = match &self.kind {
            NetKind::Stream { storage, .. } => RoutedChannel::Stream {
                fifo: graph.co_located[*storage].name.clone(),
            },
            NetKind::Axi { bus, channel } => RoutedChannel::Axi {
                endpoint: bus.0.clone(),
                bank: bus.1,
                channel: *channel,
            },
            NetKind::LaunchReset => {
                reset = Some(control(self.dst, ControlChannel::Reset));
                control(self.dst, ControlChannel::Launch)
            }
            NetKind::Completion => control(self.src, ControlChannel::Completion),
        };
        (first, reset)
    }
}

fn cross_slot_nets<'g>(
    graph: &'g FloorGraph,
    regions: &'g [Cell],
) -> impl Iterator<Item = (RouteNet, &'g DirectedNet)> {
    graph.nets.iter().filter_map(move |edge| {
        let net = RouteNet {
            src: regions[edge.src],
            dst: regions[edge.dst],
            width: edge.width,
        };
        (net.src != net.dst).then_some((net, edge))
    })
}

/// The flip-flops each slot may still spend on routed Body registers.
///
/// Start with placed usage. Grant extra Body registers only where
/// crossing storage frees more FF than every Head and Tail can consume.
fn register_budgets<'a>(
    baseline: &BTreeMap<Cell, Area>,
    device: &Device,
    caps: ExactDseResourceCaps,
    scheme: PipelineScheme,
    crossings: impl Iterator<Item = (RouteNet, &'a DirectedNet)>,
) -> RegisterBudget {
    let mut reserved: BTreeMap<_, _> = baseline.iter().map(|(&slot, a)| (slot, a.ff)).collect();
    for (net, edge) in crossings {
        let head = reserved.entry(net.src).or_default();
        *head = head.saturating_add(u64::from(net.width));
        let tail = reserved.entry(net.dst).or_default();
        let amount = if let Some((depth, old)) = edge.kind.storage(net.width) {
            *tail = tail.saturating_sub(old.ff);
            // A detour can only grow the Tail. Below the BRAM threshold
            // reserve the most costly storage shape in flip-flops.
            let vertical = net.src.1.abs_diff(net.dst.1);
            let hops = net.src.0.abs_diff(net.dst.0) + vertical;
            let minimum = match scheme {
                PipelineScheme::Single => hops - 1,
                PipelineScheme::Double => 2 * hops,
                PipelineScheme::SingleHDoubleV => hops - 1 + 2 * vertical,
            };
            let shortest = handshake_tail_depth(depth, minimum).unwrap_or(u32::MAX);
            fifo_area(net.width - 2, shortest.max(BLOCK_RAM_MIN_DEPTH - 1)).ff
        } else {
            u64::from(net.width)
        };
        *tail = tail.saturating_add(amount);
    }
    for slot in &device.slots {
        let cell = (slot.x, slot.y);
        let capacity = caps.capacity(Resource::Ff, &slot.area);
        let placed = baseline.get(&cell).map_or(0, |area| area.ff);
        let used = reserved.entry(cell).or_default();
        *used = capacity.saturating_sub(placed.min(*used));
    }
    RegisterBudget {
        scheme,
        available: reserved,
    }
}

/// Replace pre-routing FIFO estimates with generated Head/Body/Tail pipeline
/// resources, then enforce independent logic and block-resource caps.
pub(crate) fn route_assignment(
    graph: &FloorGraph,
    assignment: &mut crate::partition::Assignment,
    device: &Device,
    scheme: PipelineScheme,
    caps: ExactDseResourceCaps,
    solver: &dyn Solver,
    opts: &SolveOpts,
) -> Result<Vec<PipelineRoute>, PipelineError> {
    let regions = &assignment.regions;
    let usage = &mut assignment.slot_usage;
    // Enumerate the directed nets in the same order at readback, without
    // retaining a second list of owners alongside the solver inputs.
    let mut outputs = 0;
    let paths = {
        let crossings =
            cross_slot_nets(graph, regions).inspect(|(_, edge)| outputs += edge.channel_count());
        let budget = register_budgets(usage, device, caps, scheme, crossings);
        let nets = cross_slot_nets(graph, regions).map(|(net, _)| net);
        route_nets(nets, device, Some(&budget), solver, opts)?
    };
    let mut routes = Vec::with_capacity(outputs);
    for (path, (net, edge)) in paths.into_iter().zip(cross_slot_nets(graph, regions)) {
        let registers = pipeline_reg_cells(&path, scheme);
        // Launch and Reset share all stages. Account for both before
        // expanding the bundle into the two physical pipelines.
        let (channel, reset) = edge.channels(graph);
        edge.kind
            .account(usage, net, &registers)
            .map_err(|detail| PipelineError::Accounting {
                link: channel_label(&channel).to_string(),
                detail,
            })?;
        let stages = std::iter::repeat_n((path, registers), edge.channel_count());
        let channels = std::iter::once(channel).chain(reset);
        for (channel, (route, reg_regions)) in channels.zip(stages) {
            routes.push(PipelineRoute {
                channel,
                route,
                scheme,
                reg_regions,
            });
        }
    }
    validate_realized_usage(usage, device, caps)?;
    Ok(routes)
}

/// Use the same channel identity in resource diagnostics and XDC stage checks.
pub(crate) fn channel_label(channel: &RoutedChannel) -> impl std::fmt::Display + '_ {
    std::fmt::from_fn(move |f| match channel {
        RoutedChannel::Stream { fifo } => f.write_str(fifo),
        RoutedChannel::Axi {
            endpoint, channel, ..
        } => {
            let tapa_ir::AxiEndpoint { instance, port, .. } = endpoint;
            write!(f, "{instance}.{port} {}", channel.rtl_name())
        }
        RoutedChannel::Control { instance, channel } => {
            write!(f, "{instance} {}", channel.rtl_name())
        }
    })
}

impl NetKind {
    /// Logical depth and storage already charged at placement.
    fn storage(&self, width: u32) -> Option<(u32, Area)> {
        match *self {
            Self::Stream { depth, .. } => Some((depth, stream_storage_area(width - 2, depth))),
            Self::Axi { .. } => Some((AXI_PIPELINE_DEPTH, Area::default())),
            Self::LaunchReset | Self::Completion => None,
        }
    }

    /// Charge one directed crossing at its routed width. The router
    /// selects only paths with these endpoints and provides the Body slots.
    fn account(
        &self,
        usage: &mut BTreeMap<Cell, Area>,
        RouteNet { src, dst, width }: RouteNet,
        bodies: &[Cell],
    ) -> Result<(), String> {
        // A handshake replaces the Tail with storage and qualifies VALID
        // at the Head. Control pipelines use registers at both ends.
        let registers = Area {
            ff: u64::from(width),
            ..Area::default()
        };
        let mut head = registers;
        let tail = if let Some((depth, old)) = self.storage(width) {
            let current = usage.entry(dst).or_default();
            *current = current.checked_sub(old).ok_or_else(|| {
                format!("baseline usage in `{dst:?}` does not contain its FIFO estimate")
            })?;
            head.lut = 1;
            let level = u32::try_from(bodies.len()).map_err(|_| "Body level exceeds u32")?;
            let depth = handshake_tail_depth(depth, level).ok_or("Tail depth overflows u32")?;
            fifo_area(width - 2, depth)
        } else {
            registers
        };

        let ends = [(dst, tail), (src, head)];
        let body = bodies.iter().map(|&slot| (slot, registers));
        for (region, area) in ends.into_iter().chain(body) {
            let current = usage.entry(region).or_default();
            *current = current
                .checked_add(area)
                .ok_or_else(|| format!("resource count overflows in `{region:?}`"))?;
        }
        Ok(())
    }
}

fn validate_realized_usage(
    usage: &BTreeMap<Cell, Area>,
    device: &Device,
    caps: ExactDseResourceCaps,
) -> Result<(), PipelineError> {
    for (&(x, y), used_area) in usage {
        let coor = Coor::slot(x, y);
        let slot = device
            .slot(x, y)
            .ok_or_else(|| PipelineError::BadRegion(coor.to_string()))?;
        for resource in device.placement_resources() {
            let used = resource.amount(used_area);
            let allowed = caps.capacity(resource, &slot.area);
            if used > allowed {
                return Err(PipelineError::RealizedCapacity {
                    region: coor.to_string(),
                    resource: resource.name(),
                    used,
                    limit: allowed,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::select_device;
    use crate::graph::fixtures::{logic_area, mmap_graph, mmap_interface, stream_graph};
    use tapa_ir::{floorplanned_fifo_storage_depth, global_controller_instance_name};

    fn scaled_area(area: Area, limit: f64) -> Area {
        let caps = ExactDseResourceCaps::new(limit, None);
        Area::from_amounts(|resource| caps.capacity(resource, &area))
    }

    fn one_stream_graph(depth: u32, producer: Area, consumer: Area) -> FloorGraph {
        stream_graph([("q".into(), 32)], depth, producer, consumer)
    }

    /// Name each endpoint independently of graph insertion order.
    fn placed_regions(graph: &FloorGraph, first: (&str, Cell), second: (&str, Cell)) -> [Cell; 2] {
        assert_eq!(graph.vertices.len(), 2);
        let mut slots = [(0, 0); 2];
        for (name, cell) in [first, second] {
            slots[graph.index_of(name).expect(name)] = cell;
        }
        slots
    }

    fn stream_regions(graph: &FloorGraph, destination: Cell) -> [Cell; 2] {
        placed_regions(graph, ("Producer_0", (0, 0)), ("Consumer_0", destination))
    }

    fn one_mmap_graph() -> (FloorGraph, [Cell; 2]) {
        let flat = tapa_ir::flatten(&mmap_graph()).expect("flatten mmap graph");
        let graph = FloorGraph::build_with_memory(&flat, &[mmap_interface()]).expect("floor graph");
        let regions = placed_regions(&graph, ("Reader_0", (1, 0)), ("__tapa_bank_hbm_0", (0, 0)));
        (graph, regions)
    }

    fn one_controlled_task_graph() -> (FloorGraph, [Cell; 2]) {
        use crate::graph::fixtures::{arg, task_graph, typed_port};
        let scalar = |name| typed_port("scalar", name, "unsigned", 32);
        let design = task_graph(
            "Top",
            tapa_ir::Target::XilinxHls,
            serde_json::json!({
                "Top": {"level": "upper", "ports": [scalar("n")],
                    "tasks": {"Worker": [{"name": "worker#0", "args": {"count": arg("n", "scalar")}}]}},
                "Worker": {"level": "lower", "ports": [scalar("count")]}
            }),
        );
        let flat = tapa_ir::flatten(&design).expect("flatten control graph");
        let graph = FloorGraph::build_with_interfaces(
            &flat,
            &[],
            Some(crate::graph::ControlInterface::default()),
            None,
        )
        .expect("floor graph");
        let regions = placed_regions(
            &graph,
            (global_controller_instance_name(), (0, 0)),
            ("worker#0", (0, 2)),
        );
        (graph, regions)
    }

    fn plan_single(
        graph: &FloorGraph,
        regions: &[Cell],
        baseline: &BTreeMap<Cell, Area>,
    ) -> Vec<PipelineRoute> {
        use crate::solver::{CbcSolver, SolverError};

        let mut slot_usage = baseline_usage(graph, regions);
        slot_usage.extend(baseline);
        match route_assignment(
            graph,
            &mut crate::partition::Assignment {
                regions: regions.to_vec(),
                slot_usage,
            },
            select_device("u280", None).expect("u280"),
            PipelineScheme::Single,
            ExactDseResourceCaps::new(MAX_USAGE_LIMIT, None),
            &CbcSolver::new(),
            &SolveOpts {
                threads: Some(1),
                ..SolveOpts::default()
            },
        ) {
            Ok(routes) => routes,
            Err(PipelineError::Route(RouteError::Solver(SolverError::Spawn { .. }))) => {
                crate::solver::missing_cbc()
            }
            Err(error) => panic!("routing failed: {error}"),
        }
    }

    fn baseline_usage(graph: &FloorGraph, regions: &[Cell]) -> BTreeMap<Cell, Area> {
        let mut usage: BTreeMap<Cell, Area> = BTreeMap::new();
        for (vertex, &region) in graph.vertices.iter().zip(regions) {
            let entry = usage.entry(region).or_default();
            *entry = entry.checked_add(vertex.area).expect("test area fits");
        }
        usage
    }

    /// Charge the crossing nets with the specified Body locations.
    /// The AXI tests check `ReadData` in isolation.
    fn realize_slot_usage(
        graph: &FloorGraph,
        regions: &[Cell],
        baseline: &BTreeMap<Cell, Area>,
        bodies: &[Cell],
    ) -> Result<BTreeMap<Cell, Area>, PipelineError> {
        let mut usage = baseline.clone();
        for (net, edge) in cross_slot_nets(graph, regions) {
            if matches!(edge.kind, NetKind::Axi { channel, .. } if channel != tapa_ir::AxiChannel::ReadData)
            {
                continue;
            }
            edge.kind
                .account(&mut usage, net, bodies)
                .expect("account net");
        }
        validate_realized_usage(
            &usage,
            select_device("u280", None).expect("u280"),
            ExactDseResourceCaps::new(MAX_USAGE_LIMIT, None),
        )?;
        Ok(usage)
    }

    #[test]
    fn routing_retains_parallel_streams_aggregated_by_placement() {
        let graph = stream_graph(
            [("q32".into(), 32), ("q64".into(), 64)],
            2,
            Area::default(),
            Area::default(),
        );
        let regions = stream_regions(&graph, (1, 0));
        let published = graph
            .materialize_regions(&regions)
            .expect("FIFO aliases destination");

        assert_eq!(published["q32_Top"], published["Consumer_0"]);
        assert_eq!(published["q64_Top"], published["Consumer_0"]);
        assert_eq!(graph.placement_edges.len(), 1);
        assert_eq!(graph.placement_edges[0].width, 35 + 67);
        let nets = cross_slot_nets(&graph, &regions).collect::<Vec<_>>();
        assert_eq!(nets.len(), 2);
        assert!(nets
            .iter()
            .all(|(net, _)| (net.src, net.dst) == ((0, 0), (1, 0))));
        for (fifo, width) in [("q32_Top", 35), ("q64_Top", 67)] {
            let expected = RoutedChannel::Stream { fifo: fifo.into() };
            assert!(
                nets.iter().any(
                    |(net, edge)| edge.channels(&graph) == (expected.clone(), None)
                        && net.width == width
                ),
                "{fifo}"
            );
        }
    }

    #[test]
    fn axi_channels_share_the_router_with_protocol_correct_directions() {
        let (graph, regions) = one_mmap_graph();
        let nets = cross_slot_nets(&graph, &regions).collect::<Vec<_>>();
        assert_eq!(nets.len(), 5);
        for (net, group) in nets {
            let RoutedChannel::Axi { channel, .. } = group.channels(&graph).0 else {
                panic!("expected AXI net")
            };
            match channel {
                tapa_ir::AxiChannel::ReadAddress
                | tapa_ir::AxiChannel::WriteAddress
                | tapa_ir::AxiChannel::WriteData => {
                    assert_eq!((net.src, net.dst), ((1, 0), (0, 0)));
                }
                tapa_ir::AxiChannel::ReadData | tapa_ir::AxiChannel::WriteResponse => {
                    assert_eq!((net.src, net.dst), ((0, 0), (1, 0)));
                }
            }
        }

        let realized = realize_slot_usage(
            &graph,
            &regions,
            &BTreeMap::from([((1, 0), logic_area(10, 20))]),
            &[],
        )
        .expect("account AXI pipeline");
        assert_eq!(
            realized[&(0, 0)],
            logic_area(1, 38),
            "the bank-side read-data Head is charged at the route source"
        );
        assert_eq!(
            realized[&(1, 0)],
            logic_area(10, 20)
                .checked_add(fifo_area(36, 8))
                .expect("area fits"),
            "the child-side read-data Tail carries the two-entry AXI buffer plus grace"
        );
    }

    #[test]
    fn control_launch_and_reset_share_one_forward_router_net() {
        let (graph, regions) = one_controlled_task_graph();
        let [(forward, launch), (back, _)]: [_; 2] = cross_slot_nets(&graph, &regions)
            .collect::<Vec<_>>()
            .try_into()
            .expect("one forward bundle and one completion");
        assert_eq!(forward.width, 35, "34-bit launch plus one reset bit");
        let control = |channel| RoutedChannel::Control {
            instance: "worker#0".into(),
            channel,
        };
        assert_eq!(
            launch.channels(&graph),
            (
                control(ControlChannel::Launch),
                Some(control(ControlChannel::Reset))
            )
        );
        assert_eq!((forward.src, forward.dst), ((0, 0), (0, 2)));
        assert_eq!((back.src, back.dst), ((0, 2), (0, 0)));

        let colocated = [(1, 1); 2];
        assert!(
            cross_slot_nets(&graph, &colocated).next().is_none(),
            "co-located control remains a direct wire"
        );
    }

    #[test]
    fn published_launch_and_reset_routes_are_identical() {
        let (graph, regions) = one_controlled_task_graph();
        let routes = plan_single(&graph, &regions, &BTreeMap::new());
        assert_eq!(routes.len(), 3);
        let find = |expected| {
            routes
                .iter()
                .find(|route| {
                    matches!(route.channel, RoutedChannel::Control { channel, .. } if channel == expected)
                })
                .expect("control route")
        };
        let launch = find(ControlChannel::Launch);
        let reset = find(ControlChannel::Reset);
        assert_eq!(launch.route, reset.route);
        assert_eq!(launch.reg_regions, reset.reg_regions);
        assert_eq!(launch.scheme, reset.scheme);

        let mut plan = tapa_ir::FloorplanResult {
            device: "u280".to_owned(),
            grid: (2, 3),
            routes,
            regions: graph.materialize_regions(&regions).unwrap(),
            slot_usage: BTreeMap::new(),
        };
        plan.routed(None)
            .expect("generated routes match their placements");
        plan.routes[0].route.reverse();
        let error = plan
            .routed(None)
            .expect_err("reversed control endpoints must fail");
        assert!(error.contains("global controller placement"), "{error}");
    }

    #[test]
    fn register_budgets_leave_a_slot_what_placement_did_not_take() {
        let device = select_device("u280", None).expect("u280");
        let capacity = scaled_area(device.slot(0, 1).expect("slot").area, 0.7).ff;
        let baseline = BTreeMap::from([((0, 1), logic_area(0, capacity - 100))]);

        let caps = ExactDseResourceCaps::new(0.7, None);
        let scheme = PipelineScheme::Single;
        let budgets =
            |usage| register_budgets(usage, device, caps, scheme, std::iter::empty()).available;
        let overfull = BTreeMap::from([((0, 1), logic_area(0, capacity + 1))]);
        assert_eq!(
            budgets(&overfull)[&(0, 1)],
            0,
            "an overfull slot cannot spend more"
        );
        let budgets = budgets(&baseline);

        assert_eq!(budgets[&(0, 1)], 100, "only what placement left over");
        assert_eq!(
            budgets[&(1, 1)],
            scaled_area(device.slot(1, 1).expect("slot").area, 0.7).ff,
            "an untouched slot keeps its whole derated budget",
        );
        assert_eq!(
            budgets.len(),
            device.slots.len(),
            "every slot gets a budget"
        );
    }

    /// The router must route *around* a slot with no room rather than leave the
    /// overflow for resource accounting to reject after the fact.
    #[test]
    fn routing_detours_around_a_slot_with_no_register_budget() {
        let graph = one_stream_graph(2, Area::default(), Area::default());
        let device = select_device("u280", None).expect("u280");
        let regions = stream_regions(&graph, (0, 2));
        // Fill the only intermediate slot on the direct path.
        let baseline = BTreeMap::from([(
            (0, 1),
            scaled_area(device.slot(0, 1).expect("slot").area, MAX_USAGE_LIMIT),
        )]);
        let unconstrained = plan_single(&graph, &regions, &BTreeMap::new());
        assert_eq!(
            unconstrained[0].reg_regions,
            [(0, 1)],
            "with room to spare the straight path is shortest",
        );

        let constrained = plan_single(&graph, &regions, &baseline);
        assert!(
            !constrained[0].reg_regions.contains(&(0, 1)),
            "the full slot must hold no Body registers: {:?}",
            constrained[0],
        );
        assert_eq!(constrained[0].route.first().copied(), Some((0, 0)),);
        assert_eq!(constrained[0].route.last().copied(), Some((0, 2)),);
    }

    #[test]
    fn control_pipeline_accounts_head_body_and_tail_flip_flops() {
        let (graph, regions) = one_controlled_task_graph();
        let source = (0, 0);
        let body = (0, 1);
        let destination = (0, 2);
        let realized = realize_slot_usage(
            &graph,
            &regions,
            &BTreeMap::from([(source, Area::default()), (destination, Area::default())]),
            &[body],
        )
        .expect("account control pipelines");
        for region in [&source, &body, &destination] {
            assert_eq!(
                realized[region],
                logic_area(0, 36),
                "34 launch + reset + completion registers in {region:?}"
            );
        }
    }

    #[test]
    fn realized_usage_replaces_fifo_and_places_pipeline_registers() {
        let graph = one_stream_graph(120, logic_area(10, 20), logic_area(50, 60));
        let source = (0, 0);
        let body = (0, 1);
        let destination = (0, 2);
        let regions = stream_regions(&graph, destination);
        let baseline = baseline_usage(&graph, &regions);

        let realized =
            realize_slot_usage(&graph, &regions, &baseline, &[body]).expect("realized usage");

        assert_eq!(
            fifo_area(33, 128),
            Area {
                lut: 33,
                bram_18k: 1,
                ..Area::default()
            },
            "depth 120 plus one Body crosses the Tail's BRAM threshold"
        );
        assert_eq!(
            realized[&source],
            logic_area(11, 55),
            "source task plus one Head gate and 35 Head registers"
        );
        assert_eq!(realized[&body], logic_area(0, 35));
        assert_eq!(
            realized[&destination],
            Area {
                lut: 83,
                ff: 60,
                bram_18k: 1,
                ..Area::default()
            },
            "destination task plus the expanded Tail, without the old FIFO"
        );
    }

    #[test]
    fn realized_usage_fails_above_the_retry_envelope() {
        let graph = one_stream_graph(2, Area::default(), Area::default());
        let device = select_device("u280", None).expect("u280");
        let source = (0, 0);
        let destination = (1, 0);
        let regions = stream_regions(&graph, destination);
        let mut baseline = baseline_usage(&graph, &regions);
        let ff_limit = scaled_area(
            device.slot(0, 0).expect("source slot").area,
            MAX_USAGE_LIMIT,
        )
        .ff;
        baseline.entry(source).or_default().ff = ff_limit - 34;

        let error = realize_slot_usage(&graph, &regions, &baseline, &[])
            .expect_err("the Head exceeds the FF envelope");
        assert!(matches!(
            error,
            PipelineError::RealizedCapacity {
                ref region,
                resource: "FF",
                used,
                limit,
            } if region == &Coor::slot(source.0, source.1).to_string() && used == ff_limit + 1 && limit == ff_limit
        ));
        assert!(error.to_string().contains("--usage-limit"));
    }

    #[test]
    fn realized_usage_honors_distinct_logic_and_block_caps() {
        let device = select_device("u280", None).expect("u280");
        let region = (0, 0);
        let capacity = device.slot(0, 0).expect("slot").area;
        let logic_limit = 0.5;
        let block_limit = 0.6;
        let logic_capacity = scaled_area(capacity, logic_limit);
        let block_heavy = Area {
            bram_18k: logic_capacity.bram_18k + 1,
            dsp: logic_capacity.dsp + 1,
            uram: logic_capacity.uram + 1,
            ..Area::default()
        };

        let validate = |usage| {
            validate_realized_usage(
                &BTreeMap::from([(region, usage)]),
                device,
                ExactDseResourceCaps::new(logic_limit, Some(block_limit)),
            )
        };
        validate(block_heavy).expect("block resources between the logic and block caps are legal");

        for (resource, over_limit) in [
            (
                Resource::Lut,
                Area {
                    lut: logic_capacity.lut + 1,
                    ..block_heavy
                },
            ),
            (
                Resource::Ff,
                Area {
                    ff: logic_capacity.ff + 1,
                    ..block_heavy
                },
            ),
        ] {
            let error = validate(over_limit)
                .expect_err("logic resources must remain bounded by the logic cap");
            assert!(matches!(
                error,
                PipelineError::RealizedCapacity {
                    region: ref failed_region,
                    resource: failed_resource,
                    ..
                } if failed_region == &Coor::slot(region.0, region.1).to_string() && failed_resource == resource.name()
            ));
        }
    }

    #[test]
    fn non_crossing_shallow_fifo_keeps_registered_ready_baseline() {
        let graph = one_stream_graph(16, Area::default(), Area::default());
        let region = (0, 0);
        let regions = stream_regions(&graph, region);
        let baseline = baseline_usage(&graph, &regions);
        assert_eq!(
            baseline[&region],
            fifo_area(33, floorplanned_fifo_storage_depth(16)),
        );

        let realized =
            realize_slot_usage(&graph, &regions, &baseline, &[]).expect("non-crossing usage");
        assert_eq!(realized, baseline);
    }

    #[test]
    fn crossing_shallow_fifo_replaces_registered_ready_baseline() {
        let graph = one_stream_graph(16, Area::default(), Area::default());
        let source = (0, 0);
        let destination = (1, 0);
        let regions = stream_regions(&graph, destination);
        let baseline = baseline_usage(&graph, &regions);
        assert_eq!(
            baseline[&destination],
            fifo_area(33, floorplanned_fifo_storage_depth(16)),
        );

        let realized =
            realize_slot_usage(&graph, &regions, &baseline, &[]).expect("crossing usage");
        assert_eq!(realized[&source], logic_area(1, 35));
        assert_eq!(
            realized[&destination],
            fifo_area(33, 22),
            "the crossing Tail uses logical depth plus six safety entries",
        );
    }

    #[test]
    fn body_cells_follow_the_scheme_at_each_boundary() {
        use PipelineScheme::{Double, Single, SingleHDoubleV};
        let straight = [(0, 0), (0, 1), (0, 2)];
        assert_eq!(pipeline_reg_cells(&straight, Single), [(0, 1)]);
        assert_eq!(
            pipeline_reg_cells(&straight, Double),
            [(0, 0), (0, 1), (0, 1), (0, 2)]
        );
        assert_eq!(
            pipeline_reg_cells(&straight, SingleHDoubleV),
            [(0, 0), (0, 1), (0, 1), (0, 1), (0, 2)],
            "the middle slot needs its Single register and one for each vertical hop"
        );

        for scheme in [Single, SingleHDoubleV] {
            assert!(
                pipeline_reg_cells(&[(0, 0), (1, 0)], scheme).is_empty(),
                "adjacent horizontal crossing with {scheme:?}"
            );
        }
        // Vertical then horizontal, and a vertical hop between horizontal hops.
        assert_eq!(
            pipeline_reg_cells(&[(0, 0), (0, 1), (1, 1)], SingleHDoubleV),
            [(0, 0), (0, 1), (0, 1)]
        );
        assert_eq!(
            pipeline_reg_cells(&[(0, 0), (1, 0), (1, 1), (0, 1)], SingleHDoubleV),
            [(1, 0), (1, 0), (1, 1), (1, 1)]
        );
    }

    /// Strip whitespace so source checks survive reformatting.
    fn squeeze(text: &str) -> String {
        text.split_whitespace().collect()
    }

    /// Assert the codegen RTL rules the storage model encodes, and return
    /// the Tail depth they give a crossing of `depth` and `body_level`.
    fn codegen_rtl_tail_depth(depth: u32, body_level: u32) -> u32 {
        let pipeline = squeeze(include_str!(
            "../../../tapa-codegen/assets/verilog/tapa_hs_pipeline.v"
        ));
        for parameter in [
            "parameterGRACE_PERIOD=BODY_LEVEL*2+2,",
            "parameterREAL_DEPTH=GRACE_PERIOD+DEPTH+4,",
            "fifo_almost_full#(",
        ] {
            assert!(
                pipeline.contains(parameter),
                "tapa_hs_pipeline.v: {parameter}"
            );
        }
        let relay = squeeze(include_str!(
            "../../../tapa-codegen/assets/verilog/relay_station.v"
        ));
        assert!(relay.contains(concat!(
            "fifo#(.DATA_WIDTH(DATA_WIDTH),.ADDR_WIDTH(ADDR_WIDTH),.DEPTH(DEPTH),",
            ".EARLY_BACKPRESSURE(1),.GRACE_PERIOD(GRACE_PERIOD))storage("
        )));
        let fifo = squeeze(include_str!("../../../tapa-codegen/assets/verilog/fifo.v"));
        assert!(fifo.contains("if(DEPTH==1&&EARLY_BACKPRESSURE==0)begin:d1fifo_fwd#("));
        assert!(fifo.contains(concat!(
            "elseif(DEPTH>=128)begin:ram",
            r#"localparamStyle=DATA_WIDTH>=36&&DEPTH>=4096?"ultra":"block";"#,
            "fifo_bram#(.MEM_STYLE(Style),"
        )));
        assert!(fifo.contains("endelsebegin:srlfifo_srl#("));
        (body_level * 2 + 2) + depth + 4
    }

    /// The storage model above stands in for RTL that tapa-codegen emits and
    /// this crate cannot depend on. Pin each assumption to the text it
    /// models, so a change to either side alone fails here:
    /// - a crossing's Tail is `tapa_hs_pipeline`'s `fifo_almost_full` of
    ///   `REAL_DEPTH = GRACE_PERIOD + DEPTH + 4` entries, with
    ///   `GRACE_PERIOD = BODY_LEVEL * 2 + 2`; AXI channels instantiate it
    ///   with `DEPTH` 2;
    /// - both kinds of FIFO use `fifo.v` to select URAM from 36 bits by
    ///   4096 entries, else in block RAM from 128 entries, else in SRLs.
    #[test]
    fn storage_model_matches_the_codegen_rtl() {
        // The codegen integration test checks the actual DEPTH parameter
        // of all five AXI channels. Check the planner's use of it below.
        let area = fifo_area;
        assert!(area(36, 4096).uram > 0 && area(36, 4096).bram_18k == 0);
        assert!(area(35, 4096).uram == 0 && area(35, 4096).bram_18k > 0);
        assert!(area(36, 4095).uram == 0 && area(36, 4095).bram_18k > 0);
        assert!(area(33, 128).bram_18k > 0 && area(33, 127).bram_18k == 0);

        // A stream crossing two hops leaves one Single Body: BODY_LEVEL 1.
        let depth = 16;
        let graph = one_stream_graph(depth, Area::default(), Area::default());
        let regions = stream_regions(&graph, (0, 2));
        let realized = realize_slot_usage(
            &graph,
            &regions,
            &baseline_usage(&graph, &regions),
            &[(0, 1)],
        )
        .expect("stream crossing");
        assert_eq!(
            realized[&(0, 2)],
            area(33, codegen_rtl_tail_depth(depth, 1))
        );

        // An AXI Double crossing of one hop: BODY_LEVEL 2. The Bodies add
        // only flip-flops, so the Tail shows in the LUT count.
        let (graph, regions) = one_mmap_graph();
        let baseline = baseline_usage(&graph, &regions);
        let realized = realize_slot_usage(&graph, &regions, &baseline, &[(0, 0), (1, 0)])
            .expect("AXI crossing");
        assert_eq!(
            realized[&(1, 0)].lut - baseline[&(1, 0)].lut,
            area(
                mmap_interface()
                    .bus
                    .physical_width(tapa_ir::AxiChannel::ReadData)
                    - 2,
                codegen_rtl_tail_depth(2, 2)
            )
            .lut,
        );
    }
}
