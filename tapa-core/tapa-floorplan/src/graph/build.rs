//! `FloorGraph` construction: task clustering, FIFO co-location, and the
//! optional memory/control interface expansion.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tapa_ir::port::sanitize_array_name;
use tapa_ir::task::PortDeclarations;
use tapa_ir::transforms::TaskOccurrence;
use tapa_ir::{
    global_controller_instance_name, Area, ControlChannel, EndpointRef, FifoBindings, MemoryBank,
    PortBinding, TaskGraph,
};

use crate::graph::floor_graph::{
    handshake_payload_width, ram_area, stream_storage_area, CoLocatedInstance, ControlInterface,
    DirectedNet, FloorGraph, GraphError, MemoryInterface, NetKind, PlacementEdge, Vertex,
};

use super::validate::{generated_aliases, matched_memory_interfaces, validate_bus, MemoryBinding};

/// Share declaration lookups across stream, memory and control connections.
struct FloorGraphBuilder<'g> {
    flat: &'g TaskGraph,
    top: &'g tapa_ir::Task,
    ports: PortDeclarations<'g>,
    vertices: Vec<Vertex>,
    task_vertices: HashMap<&'g str, std::ops::Range<usize>>,
    placement_edges: BTreeMap<(usize, usize), PlacementEdge>,
    nets: Vec<DirectedNet>,
    co_located: Vec<CoLocatedInstance>,
}

/// A fabric bank needs a placement vertex on its first enabled channel.
/// NoC ports take a local NMU even when all their channels are disabled.
pub enum BankPlacement {
    Noc,
    Fabric(Option<usize>),
}

/// Retain upper controllers as aliases of the global placement vertex.
/// Vertex and edge order determine the canonical placement-model fingerprint.
pub fn build_with_scopes(
    flat: &TaskGraph,
    occurrences: &[TaskOccurrence],
    memory: &[MemoryInterface],
    banks: BTreeMap<MemoryBank, BankPlacement>,
    control: Option<ControlInterface>,
    global_anchor: Option<&str>,
    width: &crate::StreamDataWidth<'_>,
) -> Result<FloorGraph, GraphError> {
    let top = flat
        .tasks
        .get(&flat.top)
        .ok_or_else(|| GraphError::MissingTop(flat.top.clone()))?;
    let mut builder = FloorGraphBuilder {
        flat,
        top,
        ports: PortDeclarations::of_tasks(&flat.tasks),
        vertices: Vec::new(),
        task_vertices: HashMap::new(),
        placement_edges: BTreeMap::new(),
        nets: Vec::new(),
        co_located: Vec::new(),
    };
    builder.add_task_vertices()?;
    builder.cluster_internal_fifos(width)?;
    let bindings = top
        .arguments()
        .filter(|(_, _, arg)| arg.cat.is_mmap_like())
        .map(|raw @ ((def, index, _), ..)| {
            let binding = builder.ports.binding(&flat.top, raw);
            let id = builder.task_vertices[def].start + index;
            (id, builder.vertices[id].name.as_str(), binding)
        });
    let interfaces = matched_memory_interfaces(bindings, memory)?;
    let names = top.control_names(flat.target);
    builder.add_memory_interfaces(&interfaces, banks, &names)?;
    let (aliases, control_count) = generated_aliases(
        top,
        &builder.vertices,
        &builder.co_located,
        &interfaces,
        control,
        occurrences,
        &names,
    )?;
    builder.co_located.reserve_exact(aliases.len());
    builder.co_located.extend(aliases);
    if control.is_some() {
        builder.nets.reserve_exact(control_count);
        builder.add_control_interface(global_anchor)?;
    }
    Ok(FloorGraph {
        vertices: builder.vertices,
        placement_edges: builder.placement_edges.into_values().collect(),
        nets: builder.nets.into_boxed_slice(),
        co_located: builder.co_located,
    })
}

impl FloorGraphBuilder<'_> {
    /// Insert one placement vertex per task instance.
    ///
    /// Invocations of the same definition occupy one contiguous range.
    /// Terminal and controller vertices follow this task prefix.
    fn add_task_vertices(&mut self) -> Result<(), GraphError> {
        for (definition, calls) in self.top.tasks.iter().filter(|(_, calls)| !calls.is_empty()) {
            let task = self
                .flat
                .tasks
                .get(definition)
                .ok_or_else(|| GraphError::MissingTaskDef(definition.clone()))?;
            let start = self.vertices.len();
            self.task_vertices
                .insert(definition, start..start + calls.len());
            for (index, instance) in calls.iter().enumerate() {
                let name = instance.canonical_name(definition, index).into_owned();
                self.vertices.push(Vertex {
                    name,
                    // Custom RTL without an HLS estimate is weightless.
                    area: task.self_area.unwrap_or_default(),
                    required_tag: None,
                    materialize: true,
                    nmus: 0,
                });
            }
        }
        Ok(())
    }

    /// Add the storage of the stream `fifo` to the area of vertex `host`.
    fn charge(&mut self, host: usize, area: Area, fifo: &str) -> Result<(), GraphError> {
        self.vertices[host].area = self.vertices[host]
            .area
            .checked_add(area)
            .ok_or_else(|| GraphError::ResourceOverflow(fifo.to_owned()))?;
        Ok(())
    }

    /// Cluster each internal FIFO into its consumer-side host.
    ///
    /// The consumer-side Tail hosts each FIFO (producer fallback for a
    /// one-sided stream), and task endpoints connect directly. This keeps
    /// placement and routing on one logical topology. External passthrough
    /// FIFOs (no depth) are skipped, and every FIFO storage area is charged
    /// to its host vertex. A frame channel's banks are charged to each end
    /// that is a frame port, where codegen places that end's half of the
    /// channel when the ends land in different slots (the half's alias
    /// materializes only then); the stream between the halves is a short
    /// element FIFO. Appends the directed logical streams in
    /// `top.fifos` order.
    fn cluster_internal_fifos(
        &mut self,
        width: &crate::StreamDataWidth<'_>,
    ) -> Result<(), GraphError> {
        let streams = self
            .ports
            .fifo_bindings(self.flat, &self.flat.top, self.top);
        let aliases = self.top.frame_storage_aliases(&streams);
        for (fifo_name, fifo) in streams {
            let depth = fifo.stream_depth();
            if depth.is_none() && fifo.frame.is_none() {
                continue; // external passthrough FIFO — not a placed instance
            }
            let (data_width, physical_width) = fifo_widths(&fifo, fifo_name, width)?;

            // Use the same invocation as the width and frame lookup. Reject
            // contradictory references even on directly constructed graphs.
            let vertex =
                |role, binding: Option<PortBinding<'_>>, declared: &Option<EndpointRef>| {
                    let call = binding.map(|b| b.invocation);
                    if let Some(key) = declared
                        .as_ref()
                        .filter(|r| !call.is_some_and(|(child, i, _)| r.matches(child, i)))
                    {
                        return Err(GraphError::DanglingFifoEndpoint {
                            fifo: fifo_name.to_owned(),
                            role,
                            definition: key.0.clone(),
                            index: key.1,
                        });
                    }
                    Ok(call.map(|(child, i, _)| self.task_vertices[child].start + i))
                };
            let src = vertex("producer", fifo.producer, &fifo.definition.produced_by)?;
            let dst = vertex("consumer", fifo.consumer, &fifo.definition.consumed_by)?;
            let host = dst
                .or(src)
                .ok_or_else(|| GraphError::UnanchoredFifo(fifo_name.to_owned()))?;

            if let Some(channel) = fifo.frame {
                let banks = channel
                    .banks
                    .checked_mul(channel.frame)
                    .map(|depth| ram_area(data_width, depth))
                    .ok_or_else(|| GraphError::ResourceOverflow(fifo_name.to_owned()))?;
                let ends = [
                    (channel.producer_view, src, dst),
                    (channel.consumer_view, dst, src),
                ];
                let halves = tapa_ir::frame_channel_half_instance_names(fifo_name);
                for ((view, end, other), half) in ends.into_iter().zip(halves) {
                    let Some(end) = end.filter(|_| view) else {
                        continue;
                    };
                    self.charge(end, banks, fifo_name)?;
                    if let (Some(other), Some(_)) = (other, depth) {
                        self.co_located.push(CoLocatedInstance {
                            name: half,
                            host: end,
                            apart_from: Some(other),
                        });
                    }
                }
            }
            // A frame channel on the top's own stream has one end, the frame
            // port it sits with.
            if let Some(depth) = depth {
                self.charge(host, stream_storage_area(data_width, depth), fifo_name)?;
            }
            let storage = self.co_located.len();
            self.co_located.push(CoLocatedInstance {
                name: aliases
                    .get(fifo_name)
                    .map_or_else(|| fifo_name.to_owned(), |base| format!("{base}_fifo")),
                host,
                apart_from: None,
            });

            if let (Some(src), Some(dst), Some(depth)) = (src, dst, depth) {
                if src != dst {
                    debug_assert_eq!(
                        self.co_located[storage].name, fifo_name,
                        "only external frame views can rename their storage"
                    );
                    let kind = NetKind::Stream { storage, depth };
                    self.add_net(src, dst, physical_width, kind)
                        .ok_or_else(|| GraphError::PlacementWidthOverflow(fifo_name.to_owned()))?;
                }
            }
        }
        Ok(())
    }

    /// Expand fabric interfaces into bank terminals and directed AXI nets.
    fn add_memory_interfaces(
        &mut self,
        interfaces: &[MemoryBinding<'_>],
        mut banks: BTreeMap<MemoryBank, BankPlacement>,
        names: &tapa_ir::port::ControlNames<'_>,
    ) -> Result<(), GraphError> {
        let mut count = 0;
        for binding in interfaces {
            validate_bus(binding, names)?;
            let interface = binding.interface;
            if matches!(banks[&interface.bank], BankPlacement::Fabric(_)) {
                count += interface.channel_widths.enabled_channels().count();
            }
        }
        self.nets.reserve_exact(count);
        for binding in interfaces {
            let interface = binding.interface;
            let task_vertex = binding.task_vertex;
            let endpoint = &interface.endpoint;
            let BankPlacement::Fabric(terminal) =
                banks.get_mut(&interface.bank).expect("validated bank")
            else {
                self.vertices[task_vertex].nmus += 1;
                continue;
            };
            let mut bus = None;
            for (channel, width) in interface.channel_widths.enabled_channels() {
                let terminal = *terminal.get_or_insert_with(|| {
                    let id = self.vertices.len();
                    let tag = interface.bank.to_string();
                    let mut name = sanitize_array_name(&tag);
                    name.make_ascii_lowercase();
                    self.vertices.push(Vertex {
                        name: format!("__tapa_bank_{name}"),
                        area: Area::default(),
                        required_tag: Some(tag),
                        materialize: false,
                        nmus: 0,
                    });
                    id
                });
                if handshake_payload_width(width).is_none() {
                    return Err(GraphError::InvalidAxiWidth {
                        instance: endpoint.instance.clone(),
                        port: endpoint.port.clone(),
                        channel,
                        width,
                    });
                }
                let (src, dst) = if channel.flows_to_memory() {
                    (task_vertex, terminal)
                } else {
                    (terminal, task_vertex)
                };
                let bus = bus.get_or_insert_with(|| Arc::new((endpoint.clone(), interface.bank)));
                let kind = NetKind::Axi {
                    bus: Arc::clone(bus),
                    channel,
                };
                self.add_net(src, dst, width, kind).ok_or_else(|| {
                    GraphError::PlacementWidthOverflow(format!(
                        "{}.{} {channel:?}",
                        endpoint.instance, endpoint.port
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// Expand distributed control into the global controller vertex and control nets.
    fn add_control_interface(&mut self, global_anchor: Option<&str>) -> Result<(), GraphError> {
        let global = self.vertices.len();
        self.vertices.push(Vertex {
            name: global_controller_instance_name().to_owned(),
            // Generated control logic is charged zero area: these blocks are
            // generated after leaf HLS synthesis, so no leaf's self_area covers
            // them and there is no post-synthesis model to charge without
            // inventing numbers. The gap is deliberate and small — a handshake
            // FSM per controller against ~200k LUTs per slot — and bounded:
            // the routed control-pipeline registers, the dominant added logic,
            // ARE accounted in route_assignment, and the usage-limit envelope
            // absorbs the rest. Same trade-off as async-mmap bridges.
            area: Area::default(),
            required_tag: global_anchor.map(ToString::to_string),
            materialize: true,
            nmus: 0,
        });

        for (child, (definition, _, instance)) in self.top.invocations().enumerate() {
            let canonical = &self.vertices[child].name;
            let launch_width = self.control_launch_width(definition, instance, canonical)?;
            for channel in instance.control_channels() {
                let (src, dst, width) = channel.connection(global, child, launch_width);
                let kind = NetKind::Control { child, channel };
                self.add_net(src, dst, width, kind).ok_or_else(|| {
                    GraphError::ControlWidthOverflow {
                        instance: self.vertices[child].name.clone(),
                        channel,
                    }
                })?;
            }
        }
        Ok(())
    }

    /// Charge the unordered placement edge and retain the directed net for routing.
    fn add_net(&mut self, src: usize, dst: usize, width: u32, kind: NetKind) -> Option<()> {
        let key = (src.min(dst), src.max(dst));
        let edge = self.placement_edges.entry(key).or_insert(PlacementEdge {
            src: key.0,
            dst: key.1,
            width: 0,
            forward_width: 0,
        });
        // Each direction is bounded by the checked total.
        edge.width = edge.width.checked_add(width)?;
        if src < dst {
            edge.forward_width += width;
        }
        self.nets.push(DirectedNet {
            src,
            dst,
            width,
            kind,
        });
        Some(())
    }

    fn control_launch_width(
        &self,
        definition: &str,
        instance: &tapa_ir::TaskInstance,
        instance_name: &str,
    ) -> Result<u32, GraphError> {
        let mut width = instance.launch_header_width();
        let metadata = |port: &str, detail| GraphError::ScalarMetadata {
            instance: instance_name.to_owned(),
            port: port.to_owned(),
            detail,
        };
        let overflow = || GraphError::ControlWidthOverflow {
            instance: instance_name.to_owned(),
            channel: ControlChannel::Launch,
        };
        for port in self.flat.tasks[definition]
            .ports
            .iter()
            .filter(|port| port.cat.is_scalar())
        {
            let Some(argument) = instance.args.get(&port.name) else {
                return Err(metadata(
                    &port.name,
                    "child scalar port has no instance argument".into(),
                ));
            };
            if !argument.cat.is_scalar() {
                return Err(metadata(
                    &port.name,
                    format!(
                        "child port is scalar but its instance argument is {}",
                        argument.cat.as_str()
                    ),
                ));
            }
            if port.width == 0 {
                return Err(metadata(
                    &port.name,
                    "scalar width must be greater than zero".into(),
                ));
            }
            width = width.checked_add(port.width).ok_or_else(overflow)?;
        }

        for (name, argument) in &instance.args {
            if argument.cat.is_scalar()
                && self
                    .ports
                    .port(definition, name)
                    .is_none_or(|port| !port.cat.is_scalar())
            {
                return Err(metadata(
                    name,
                    "instance argument is scalar but child scalar port metadata is missing".into(),
                ));
            }
            if argument.cat.is_mmap_like() {
                width = width.checked_add(64).ok_or_else(overflow)?;
            }
        }
        Ok(width)
    }
}

/// FIFO storage and crossing widths. Validate the declared endpoints and
/// wire count even when the attached RTL packs the payload differently.
fn fifo_widths(
    fifo: &FifoBindings<'_>,
    fifo_name: &str,
    rtl: &crate::StreamDataWidth<'_>,
) -> Result<(u32, u32), GraphError> {
    let widths = [fifo.producer, fifo.consumer].map(|end| Some(end?.port?.width));
    if let [Some(producer), Some(consumer)] = widths {
        if producer != consumer {
            return Err(GraphError::FifoWidthMismatch {
                fifo: fifo_name.to_owned(),
                producer,
                consumer,
            });
        }
    }
    let unresolved = || GraphError::UnresolvedFifoWidth(fifo_name.to_owned());
    let declared = widths
        .into_iter()
        .flatten()
        .next()
        .and_then(|width| width.checked_add(3)) // EoT, write and full_n
        .ok_or_else(unresolved)?;
    let wires = match rtl(fifo) {
        Some(data) => data.checked_add(2).ok_or_else(unresolved)?,
        None => declared,
    };
    Ok((
        handshake_payload_width(wires).ok_or_else(unresolved)?,
        wires,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::fixtures::{stream_nets, vadd_graph};
    use crate::graph::floor_graph::{fifo_area, FloorGraph};
    use tapa_ir::floorplanned_fifo_storage_depth;

    #[test]
    fn producer_consumer_width_mismatch_fails_closed() {
        let mut flat = tapa_ir::flatten(&vadd_graph()).expect("flatten");
        // A caller can edit the flat graph before handing it to the planner.
        flat.tasks.get_mut("B").expect("consumer").ports[0].width = 64;
        let error = FloorGraph::build(&flat).expect_err("32 vs 64 must fail");
        assert!(
            matches!(
                error,
                GraphError::FifoWidthMismatch {
                    producer: 32,
                    consumer: 64,
                    ..
                }
            ),
            "got {error}"
        );
    }

    /// A frame channel is a stream of its elements whose banks sit at each
    /// end that is a frame port: codegen copies it across slots with a half
    /// there, so the halves get placement aliases at those ends.
    #[test]
    fn frame_channel_banks_sit_at_each_frame_port() {
        use crate::graph::fixtures::{arg, fifo, task_graph, typed_port};
        let leaf = |cat, name, frame: Option<u32>| {
            let mut port = typed_port(cat, name, "uint32", 32);
            port["frame"] = frame.into();
            serde_json::json!({"level": "lower", "ports": [port]})
        };
        let design = task_graph(
            "Top",
            tapa_ir::Target::XilinxHls,
            serde_json::json!({
                "Top": {"level": "upper", "ports": [
                    {"cat":"ostreams", "name":"view", "type":"uint32", "width":32, "chan_count":1},
                    typed_port("ostream", "view_0", "uint32", 32)
                ], "tasks": {
                    "A": [
                        {"args": {"out": arg("q", "oframes")}},
                        {"args": {"out": arg("view[0]", "oframes")}},
                        {"args": {"out": arg("view_0", "oframes")}}
                    ],
                    "B": [{"args": {"in": arg("q", "iframes")}}],
                    "C": [{"args": {"out": arg("r", "ostream")}}],
                    "D": [{"args": {"in": arg("r", "iframes")}}]
                }, "fifos": {
                    "q": fifo(1536, ("A", 0), ("B", 0)), "r": fifo(512, ("C", 0), ("D", 0)),
                    "view[0]": {"produced_by": ["A", 1]}, "view_0": {"produced_by": ["A", 2]}
                }},
                "A": leaf("oframes", "out", Some(512)), "B": leaf("iframes", "in", Some(512)),
                "C": leaf("ostream", "out", None), "D": leaf("iframes", "in", Some(512))
            }),
        );
        let flat = tapa_ir::flatten(&design).expect("flatten");
        let graph = FloorGraph::build(&flat).expect("a frame channel is placed");
        let area = |name: &str| graph.vertices[graph.index_of(name).expect(name)].area;
        let copy = fifo_area(
            33,
            floorplanned_fifo_storage_depth(tapa_ir::FrameChannel::COPY_DEPTH),
        );
        let three_banks = ram_area(33, 3 * 512);
        let two_banks = ram_area(33, 2 * 512);
        assert_eq!(area("A_0"), three_banks);
        assert_eq!(area("B_0"), three_banks.checked_add(copy).expect("area"));
        assert_eq!(area("C_0"), Area::default());
        assert_eq!(area("D_0"), two_banks.checked_add(copy).expect("area"));

        let host = |name: &str| {
            graph
                .co_located
                .iter()
                .find(|alias| alias.name == name)
                .map(|alias| graph.vertices[alias.host].name.clone())
        };
        assert_eq!(host("q_Top").as_deref(), Some("B_0"));
        assert_eq!(host("q_Top_send").as_deref(), Some("A_0"));
        assert_eq!(host("q_Top_recv").as_deref(), Some("B_0"));
        assert_eq!(host("r_Top_send"), None);
        assert_eq!(host("r_Top_recv").as_deref(), Some("D_0"));

        // A half exists only where its channel is split: `q` stays in one
        // slot, `r` crosses.
        let regions = graph
            .materialize_regions(&[(0, 0), (0, 0), (1, 0), (0, 0), (0, 0), (1, 0)])
            .expect("aliases");
        assert_eq!(regions["q_Top"], tapa_ir::Coor::slot(0, 0));
        assert_eq!(regions["view[0]"], tapa_ir::Coor::slot(0, 0));
        assert_eq!(
            regions["__tapa_fifo_3_view_0_fifo"],
            tapa_ir::Coor::slot(1, 0)
        );
        assert!(!regions.contains_key("q_Top_send"));
        assert!(!regions.contains_key("q_Top_recv"));
        assert_eq!(regions["r_Top_recv"], tapa_ir::Coor::slot(1, 0));

        let streams: Vec<_> = stream_nets(&graph)
            .map(|(link, depth, net)| (link, depth, net.width))
            .collect();
        assert_eq!(streams, [("q_Top", 2, 35), ("r_Top", 2, 35)]);
    }

    #[test]
    fn dangling_fifo_endpoints_fail_closed() {
        use tapa_ir::interconnect::EndpointRole::{Consumer, Producer};

        let flat = tapa_ir::flatten(&vadd_graph()).expect("flatten");
        for (role, task, index) in [(Producer, "A", 7), (Consumer, "NotATask", 0)] {
            let mut broken = flat.clone();
            let top = broken.tasks.get_mut(&broken.top).unwrap();
            let fifo = top.fifos.get_mut("fifo_VecAdd").unwrap();
            let (end, expected) = match role {
                Producer => (&mut fifo.produced_by, "producer"),
                Consumer => (&mut fifo.consumed_by, "consumer"),
            };
            *end = Some(tapa_ir::EndpointRef(task.into(), index));

            let error = FloorGraph::build(&broken).expect_err("unknown endpoint");
            assert!(
                matches!(
                    &error,
                    GraphError::DanglingFifoEndpoint { fifo, role, definition, index: i }
                        if fifo == "fifo_VecAdd" && *role == expected && definition == task && *i == index
                ),
                "{error}"
            );
            assert!(
                error.to_string().contains(&format!("{task}[{index}]")),
                "{error}"
            );
        }
    }
}
