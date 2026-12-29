//! Shared validation for every `FloorGraph` build mode: sanitized-name
//! collision rejection, generated-RTL name reservation, memory-binding
//! expectations, and bridge hierarchy checks.

use std::borrow::Cow;
use std::collections::{btree_map::Entry, BTreeMap};

use tapa_ir::port::{rtl_array_name, rtl_identifier, ControlNames};
use tapa_ir::transforms::TaskOccurrence;
use tapa_ir::{
    async_mmap_bridge_instance_name, control_pipeline_instance_name,
    global_controller_instance_name, local_controller_instance_name, AxiChannel, AxiEndpoint,
    ControlChannel, PortBinding,
};

use crate::graph::floor_graph::{
    CoLocatedInstance, ControlInterface, GraphError, MemoryInterface, Vertex,
    CONTROL_S_AXI_INSTANCE,
};

/// Reserve every generated RTL name and attach each co-located instance
/// to its placement vertex. Count the control channels as we validate them.
pub(super) fn generated_aliases(
    top: &tapa_ir::Task,
    vertices: &[Vertex],
    fifo_aliases: &[CoLocatedInstance],
    interfaces: &[MemoryBinding<'_>],
    control: Option<ControlInterface>,
    occurrences: &[TaskOccurrence],
    names: &ControlNames<'_>,
) -> Result<(Vec<CoLocatedInstance>, usize), GraphError> {
    let mut occupied = OccupiedNames::declared(top, vertices, fifo_aliases)?;
    let mut aliases = Vec::new();
    let mut alias = |name, host| {
        aliases.push(CoLocatedInstance {
            name,
            host,
            apart_from: None,
        });
    };
    for binding in interfaces {
        let interface = &binding.interface.bus;
        let port = &interface.endpoint.top_port;
        let bus = names.memory(port);
        for (channel, _) in interface.enabled_channels() {
            occupied.claim(
                channel.pipeline_instance_name(&bus),
                NameOwner::Axi(channel, port),
            )?;
        }
        if let Some(bridge) = interface.bridge_instance() {
            // A bridge's local FIFO stays with the leaf. Only AXI crosses.
            occupied.claim(bridge, NameOwner::Bridge(port))?;
            alias(bridge.to_owned(), binding.task_vertex);
        }
    }

    let Some(control) = control else {
        return Ok((aliases, 0));
    };
    // The global controller is the next and last placement vertex.
    let global = vertices.len();
    occupied.claim(
        global_controller_instance_name(),
        NameOwner::Fixed("global controller"),
    )?;
    if control.has_s_axi_control {
        occupied.claim(
            CONTROL_S_AXI_INSTANCE,
            NameOwner::Fixed("S-AXI control block"),
        )?;
        alias(CONTROL_S_AXI_INSTANCE.to_owned(), global);
    }
    let mut control_count = 0;
    for (child, (_, _, instance)) in top.invocations().enumerate() {
        let canonical = &vertices[child].name;
        let local = local_controller_instance_name(canonical);
        occupied.claim(local.clone(), NameOwner::Local(canonical))?;
        alias(local, child);
        for channel in instance.control_channels() {
            control_count += 1;
            occupied.claim(
                control_pipeline_instance_name(canonical, channel),
                NameOwner::Control(channel, canonical),
            )?;
        }
    }
    for scope in occurrences {
        let Some(controllers) = scope.scope_controllers() else {
            continue;
        };
        for name in controllers {
            occupied.claim(name.clone(), NameOwner::Upper(&scope.global_name))?;
            alias(name, global);
        }
    }
    Ok((aliases, control_count))
}

/// Placement, RTL and XDC share one namespace. Borrow the logical identity
/// and render a diagnostic only when two different owners claim a spelling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameOwner<'a> {
    Vertex(&'a Vertex),
    Stream(&'a str),
    Alias(&'a str),
    Fixed(&'static str),
    Axi(AxiChannel, &'a str),
    Bridge(&'a str),
    Local(&'a str),
    Control(ControlChannel, &'a str),
    Upper(&'a str),
}

#[derive(Default)]
struct OccupiedNames<'a>(BTreeMap<Cow<'a, str>, NameOwner<'a>>);

impl<'a> OccupiedNames<'a> {
    /// A logical object can claim both its source spelling and its emitted name.
    fn declared(
        top: &'a tapa_ir::Task,
        vertices: &'a [Vertex],
        co_located: &'a [CoLocatedInstance],
    ) -> Result<Self, GraphError> {
        let mut occupied = Self::default();
        let mut declare =
            |name: &'a str, rtl: Cow<'a, str>, owner: NameOwner<'a>| -> Result<(), GraphError> {
                occupied.claim(name, owner)?;
                if name != rtl {
                    occupied.claim(rtl, owner)?;
                }
                Ok(())
            };
        for vertex in vertices {
            let name = &vertex.name;
            declare(name, rtl_identifier(name), NameOwner::Vertex(vertex))?;
        }
        // Clustering emits a storage alias in FIFO order for every
        // placed queue or frame view. A plain port has only a logical
        // key, even if a ring supplies an unplaced element buffer.
        // Renamed banks claim their own physical name below.
        let mut storage = co_located
            .iter()
            .filter(|a| a.apart_from.is_none() && top.fifos.contains_key(&a.name))
            .peekable();
        for fifo in top.fifos.keys() {
            // Codegen rewrites only an array index. XDC needs the exact
            // resulting spelling to be a legal Verilog identifier.
            let rtl = [rtl_array_name(fifo).as_ref(), "_fifo"].concat();
            if rtl_identifier(&rtl) != rtl {
                return Err(GraphError::UnrepresentableStreamName {
                    fifo: fifo.clone(),
                    rtl,
                });
            }
            let name = if storage.next_if(|a| a.name == *fifo).is_some() {
                Cow::Owned(rtl)
            } else {
                Cow::Borrowed(fifo.as_str())
            };
            declare(fifo, name, NameOwner::Stream(fifo))?;
        }
        debug_assert_eq!(storage.count(), 0, "storage aliases must follow FIFO order");
        for alias in co_located {
            let name = &alias.name;
            // A FIFO's own co-location alias belongs to its stream.
            if !top.fifos.contains_key(name) {
                declare(name, rtl_identifier(name), NameOwner::Alias(name))?;
            }
        }
        Ok(occupied)
    }

    fn claim(
        &mut self,
        name: impl Into<Cow<'a, str>>,
        owner: NameOwner<'a>,
    ) -> Result<(), GraphError> {
        match self.0.entry(name.into()) {
            Entry::Occupied(entry) => entry.get().conflict(owner, entry.key()),
            Entry::Vacant(entry) => {
                entry.insert(owner);
                Ok(())
            }
        }
    }
}

impl NameOwner<'_> {
    /// A declaration may claim its own spelling twice. Generated names
    /// must always be fresh, including multiple aliases of one upper scope.
    fn conflict(self, other: Self, name: &str) -> Result<(), GraphError> {
        if !matches!(other, Self::Vertex(_) | Self::Stream(_) | Self::Alias(_)) {
            return Err(GraphError::GeneratedNameCollision {
                generated: name.to_owned(),
                existing: self.description(),
            });
        }
        Err(match (self, other) {
            // Distinct invocations can have identical vertex metadata.
            (Self::Vertex(a), Self::Vertex(b)) if a.name == b.name => {
                if b.materialize {
                    GraphError::DuplicateCanonicalName(b.name.clone())
                } else {
                    GraphError::DuplicateVertex(b.name.clone())
                }
            }
            _ if self == other => return Ok(()),
            (Self::Vertex(a), Self::Vertex(b)) if a.materialize && b.materialize => {
                GraphError::SanitizedNameCollision {
                    first: a.name.clone(),
                    second: b.name.clone(),
                    sanitized: name.to_owned(),
                }
            }
            _ => GraphError::NameConflict {
                name: name.to_owned(),
                first: self.description(),
                second: other.description(),
            },
        })
    }

    fn description(&self) -> String {
        match self {
            Self::Vertex(vertex) => format!("placement vertex `{}`", vertex.name),
            Self::Stream(name) => format!("stream `{name}`"),
            Self::Alias(name) => format!("co-located RTL instance `{name}`"),
            Self::Fixed(owner) => (*owner).to_owned(),
            Self::Axi(channel, port) => format!("{channel:?} AXI pipeline for `{port}`"),
            Self::Bridge(port) => format!("async mmap bridge for `{port}`"),
            Self::Local(name) => format!("local controller for `{name}`"),
            Self::Control(channel, name) => format!("{channel:?} pipeline for `{name}`"),
            Self::Upper(name) => format!("upper controller for `{name}`"),
        }
    }
}

/// One physical interface and its unique owner in the placement graph.
pub(super) struct MemoryBinding<'a> {
    pub interface: &'a MemoryInterface,
    pub task_vertex: usize,
    /// Expected data width if this port can use a FIFO bridge.
    async_width: Option<u32>,
}

pub(super) fn validate_bus(
    binding: &MemoryBinding<'_>,
    names: &ControlNames<'_>,
) -> Result<(), GraphError> {
    let interface = &binding.interface.bus;
    let AxiEndpoint {
        instance,
        port,
        top_port,
    } = &interface.endpoint;
    let unsupported = |detail| GraphError::UnsupportedMemoryInterface {
        port: top_port.clone(),
        detail,
    };
    if let Some(actual) = interface.bridge_instance() {
        let Some(width) = binding.async_width else {
            return Err(unsupported(format!(
                "plain mmap endpoint `{instance}.{port}` cannot own an async bridge"
            )));
        };
        let stable = async_mmap_bridge_instance_name(&names.memory(top_port));
        if actual != stable {
            return Err(unsupported(format!(
                "async bridge name `{actual}` does not match stable hierarchy `{stable}`"
            )));
        }
        if interface.data_width() != width {
            return Err(unsupported(format!(
                "async bridge `{actual}` has a {}-bit data bus for {width}-bit elements",
                interface.data_width()
            )));
        }
    }
    Ok(())
}

/// Pair every physical interface with one declared endpoint before
/// checking bridge names or materializing placement vertices.
pub(super) fn matched_memory_interfaces<'a, 'g>(
    bindings: impl Iterator<Item = (usize, &'g str, PortBinding<'g>)>,
    memory: &'a [MemoryInterface],
) -> Result<Vec<MemoryBinding<'a>>, GraphError> {
    let mut expected = Vec::with_capacity(memory.len());
    for (task_vertex, instance, binding) in bindings {
        let port = binding.port_name;
        let parent = binding.direct_mmap(instance).map_err(|detail| {
            GraphError::UnsupportedMemoryInterface {
                port: binding.argument.name().unwrap_or(port).to_owned(),
                detail,
            }
        })?;
        let top = parent.name.as_str();
        let async_width =
            (binding.argument.cat == tapa_ir::ArgCategory::AsyncMmap).then_some(parent.width);
        expected.push((instance, port, top, task_vertex, async_width));
    }
    // Keep declaration order for the first shared port's diagnostic.
    expected.sort_by_key(|&(_, _, top, ..)| top);
    if let Some(shared) = expected.chunk_by(|a, b| a.2 == b.2).find(|g| g.len() > 1) {
        let users = shared
            .iter()
            .map(|(instance, port, ..)| format!("{instance}.{port}"))
            .collect::<Vec<_>>();
        return Err(GraphError::UnsupportedMemoryInterface {
            port: shared[0].2.to_owned(),
            detail: format!("shared by {} child endpoints", users.join(", ")),
        });
    }
    // Restore AxiEndpoint order before checking and materializing nets.
    expected.sort_unstable_by_key(|&(instance, port, top, ..)| (instance, port, top));
    let mut provided = BTreeMap::new();
    for interface in memory {
        let ep = &interface.bus.endpoint;
        let key = (ep.instance.as_str(), ep.port.as_str(), ep.top_port.as_str());
        if provided.insert(key, interface).is_some() {
            return Err(GraphError::DuplicateMemoryInterface {
                instance: ep.instance.clone(),
                port: ep.port.clone(),
            });
        }
    }
    let mut matched = Vec::with_capacity(expected.len());
    for (instance, port, top_port, task_vertex, async_width) in expected {
        let Some(interface) = provided.remove(&(instance, port, top_port)) else {
            return Err(GraphError::MissingMemoryInterface {
                instance: instance.to_owned(),
                port: port.to_owned(),
                top_port: top_port.to_owned(),
            });
        };
        matched.push(MemoryBinding {
            interface,
            task_vertex,
            async_width,
        });
    }
    if let Some(interface) = provided.into_values().next() {
        let endpoint = &interface.bus.endpoint;
        return Err(GraphError::UnknownMemoryInterface {
            instance: endpoint.instance.clone(),
            port: endpoint.port.clone(),
            top_port: endpoint.top_port.clone(),
        });
    }
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::fixtures::{
        async_mmap_graph, async_mmap_interface, control_memory_interface, design,
        distributed_control_graph, mmap_graph, mmap_interface, vadd_with_fifo,
    };
    use crate::graph::floor_graph::FloorGraph;
    use tapa_ir::TaskGraph;

    fn name_graph(tasks: serde_json::Value) -> TaskGraph {
        let mut graph = design("VecAdd", &[("A", tapa_ir::Area::default())]);
        let top = graph.tasks.get_mut("VecAdd").unwrap();
        top.tasks.clear();
        let empty = top.clone();
        top.tasks = serde_json::from_value(tasks).unwrap();
        graph.tasks.insert("Empty".into(), empty);
        graph.validate().expect("name graph");
        graph
    }

    fn ambiguous_names() -> [(serde_json::Value, &'static str); 2] {
        [
            (
                serde_json::json!({"A": [{"name":"same","args":{}}, {"name":"same","args":{}}]}),
                "duplicate flattened instance canonical name",
            ),
            (
                serde_json::json!({"A": [{"name":"same#name","args":{}}, {"name":"same?name","args":{}}]}),
                "both sanitize to RTL name",
            ),
        ]
    }

    #[test]
    fn ambiguous_names_are_rejected_without_control_too() {
        for (tasks, expected) in ambiguous_names() {
            let design = name_graph(tasks);
            for control in [None, Some(ControlInterface::default())] {
                let error = FloorGraph::build_with_interfaces(&design, &[], control, None)
                    .expect_err("ambiguous names must fail in every build mode");
                assert!(
                    error.to_string().contains(expected),
                    "control={control:?} expected `{expected}`, got: {error}"
                );
            }
        }
    }

    #[test]
    fn fifo_and_task_names_must_be_disjoint_in_placement_and_rtl() {
        // Flattening qualifies the placement key. The RTL instance adds _fifo.
        for (fifo, child, name) in [("q", "B", "q_VecAdd"), ("fifo", "A", "fifo_VecAdd_fifo")] {
            let mut design = vadd_with_fifo(fifo);
            let top = design.tasks.get_mut(&design.top).unwrap();
            top.tasks.get_mut(child).unwrap()[0].name = Some(name.into());
            design.validate().expect("named endpoint");
            let flat = tapa_ir::flatten(&design).expect("flatten");
            let error = FloorGraph::build(&flat).expect_err("ambiguous FIFO");
            assert!(
                matches!(&error, GraphError::NameConflict { name: key, .. } if key == name),
                "{error}"
            );
        }
    }

    /// A frame view occupies a planned bank beside its producer. A
    /// plain ring stream leaves the same name available to a child.
    #[test]
    fn only_placed_ring_storage_reserves_an_instance() {
        use crate::graph::fixtures::{arg, task_graph, typed_port};
        for cat in ["ostream", "oframes"] {
            let mut ring = typed_port("ostream", "q", "int", 32);
            ring["ring"] = 4.into();
            let mut port = typed_port(cat, "out", "int", 32);
            port["frame"] = 4.into();
            let graph = task_graph(
                "Top",
                tapa_ir::Target::XilinxVitis,
                serde_json::json!({
                    "Top": {"level": "upper", "ports": [ring], "tasks": {
                        "A": [{"name": "q_fifo", "args": {"out": arg("q", cat)}}]
                    }, "fifos": {"q": {"produced_by": ["A", 0]}}},
                    "A": {"level": "lower", "ports": [port]}
                }),
            );
            let built = FloorGraph::build(&tapa_ir::flatten(&graph).unwrap());
            if cat == "ostream" {
                assert!(built.unwrap().index_of("q_fifo").is_some());
            } else {
                assert!(
                    matches!(built, Err(GraphError::NameConflict { name, .. }) if name == "q_fifo")
                );
            }
        }
    }

    #[test]
    fn stream_name_that_cannot_become_an_identifier_fails_closed() {
        // Brackets survive array sanitization when the index is not numeric.
        let flat = tapa_ir::flatten(&vadd_with_fifo("q[bad]")).expect("flatten");
        let error = FloorGraph::build(&flat).expect_err("unrepresentable stream name");
        assert!(
            matches!(
                &error,
                GraphError::UnrepresentableStreamName { fifo, rtl }
                    if fifo == "q[bad]_VecAdd" && rtl == "q[bad]_VecAdd_fifo"
            ),
            "{error}"
        );
        assert!(error.to_string().contains("legal identifier"), "{error}");
    }

    #[test]
    fn distributed_control_rejects_ambiguous_or_missing_names_and_scalars() {
        let cases = [
            (
                serde_json::json!({
                    "A": [{"name":"__tapa_global_controller","args":{}}]
                }),
                "generated RTL name",
            ),
            (
                serde_json::json!({
                    "Empty": [{"name":"stage","args":{}}],
                    "A": [{"name":"stage_VecAdd","args":{}}]
                }),
                "__tapa_local_controller_stage_VecAdd",
            ),
            (
                serde_json::json!({
                    "Empty": [{"name":"same#scope","args":{}}, {"name":"same?scope","args":{}}]
                }),
                "__tapa_control_scope_same_scope_VecAdd",
            ),
            (
                serde_json::json!({
                    "Empty": [{"name":"stage","args":{}}],
                    "A": [{"name":"__tapa_control_scope_stage_VecAdd","args":{}}]
                }),
                "__tapa_control_scope_stage_VecAdd",
            ),
        ];
        for (tasks, expected) in ambiguous_names().into_iter().chain(cases) {
            let design = name_graph(tasks);
            let projection =
                tapa_ir::transforms::flatten_with_origins(&design).expect("projection");
            let error = crate::graph::build_with_scopes(
                &projection.flat,
                &projection.occurrences,
                &[],
                BTreeMap::new(),
                Some(ControlInterface::default()),
                None,
                &|_| None,
            )
            .expect_err("invalid control graph");
            assert!(error.to_string().contains(expected), "{error}");
        }

        let mut design = distributed_control_graph();
        design
            .tasks
            .get_mut("Top")
            .unwrap()
            .tasks
            .get_mut("Ticker")
            .unwrap()[0]
            .args
            .clear();
        design.validate().expect("missing scalar");
        let flat = tapa_ir::flatten(&design).expect("flatten missing scalar");
        let error = FloorGraph::build_with_interfaces(
            &flat,
            &[control_memory_interface()],
            Some(ControlInterface::default()),
            None,
        )
        .expect_err("missing scalar must fail");
        assert!(matches!(error, GraphError::ScalarMetadata { .. }));
    }

    #[test]
    fn neither_a_bank_terminal_nor_an_async_bridge_can_alias_its_task() {
        let collision = |name| {
            let flat = tapa_ir::flatten(&async_mmap_graph(name)).expect("flatten");
            FloorGraph::build_with_memory(&flat, &[async_mmap_interface(name, true, false)])
                .expect_err("generated memory name must be unique")
        };
        assert!(matches!(
            collision("mem__m_axi"),
            GraphError::GeneratedNameCollision { generated, .. } if generated == "mem__m_axi"
        ));
        assert!(matches!(
            collision("__tapa_bank_hbm_0"),
            GraphError::DuplicateVertex(name) if name=="__tapa_bank_hbm_0"
        ));
    }

    #[test]
    fn direct_mmap_without_exact_interface_fails_closed() {
        let mut flat = tapa_ir::flatten(&mmap_graph()).expect("flatten mmap graph");
        let error = FloorGraph::build(&flat).expect_err("binding is required");
        assert!(matches!(
            error,
            GraphError::MissingMemoryInterface {
                ref instance,
                ref port,
                ref top_port,
            } if instance == "Reader_0" && port == "data" && top_port == "mem"
        ));

        // A supplied flat projection can disagree even when the endpoint
        // names and physical bus widths still match the interface.
        for (parent, child) in [(32, 64), (3, 3)] {
            flat.tasks.get_mut("Top").unwrap().ports[0].width = parent;
            flat.tasks.get_mut("Reader").unwrap().ports[0].width = child;
            assert!(matches!(
                FloorGraph::build_with_memory(&flat, &[mmap_interface()]),
                Err(GraphError::UnsupportedMemoryInterface { port, .. }) if port == "mem"
            ));
        }
        // A direct AXI master can use a different bus width. A FIFO
        // bridge has one beat per element, even when only one half is live.
        let mut edited = async_mmap_graph("Reader_0");
        edited.tasks.get_mut("Top").unwrap().ports[0].width = 16;
        edited.tasks.get_mut("Reader").unwrap().ports[0].width = 16;
        FloorGraph::build_with_memory(&edited, &[mmap_interface()]).unwrap();
        assert!(matches!(
            FloorGraph::build_with_memory(&edited, &[async_mmap_interface("Reader_0", true, false)]),
            Err(GraphError::UnsupportedMemoryInterface { detail, .. })
                if detail.contains("32-bit") && detail.contains("16-bit")
        ));
        // An edited projection can leave the bridge in a different hierarchy.
        let flat = async_mmap_graph("Reader_0");
        let mut interface = async_mmap_interface("Reader_0", true, false);
        let directions = tapa_ir::AxiDirections {
            read: true,
            write: false,
        };
        interface.bus =
            tapa_ir::AxiBus::bridge(interface.bus.endpoint, 32, directions, "old").unwrap();
        assert!(matches!(
            FloorGraph::build_with_memory(&flat, &[interface]),
            Err(GraphError::UnsupportedMemoryInterface { detail, .. })
                if detail.contains("old__m_axi") && detail.contains("mem__m_axi")
        ));
    }
}
