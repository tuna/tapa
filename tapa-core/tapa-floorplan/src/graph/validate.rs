//! Shared validation for every `FloorGraph` build mode: sanitized-name
//! collision rejection, generated-RTL name reservation, memory-binding
//! expectations, and interface-shape checks.

use std::borrow::Cow;
use std::collections::{btree_map::Entry, BTreeMap};

use tapa_ir::port::{sanitize_array_name, sanitize_identifier_name};
use tapa_ir::transforms::TaskOccurrence;
use tapa_ir::{
    async_mmap_bridge_instance_name, axi_pipeline_instance_name, control_pipeline_instance_name,
    global_controller_instance_name, local_controller_instance_name,
    scope_controller_instance_name, AxiChannel, AxiEndpoint, ControlChannel, PortBinding,
};

use super::control_channels;
use crate::graph::floor_graph::{
    CoLocatedInstance, ControlInterface, ExpectedMemoryEndpoint, GraphError, MemoryInterface,
    Vertex, CONTROL_S_AXI_INSTANCE,
};

/// Reserve every generated RTL name and attach each co-located instance
/// to its placement vertex while its owner is still known.
pub(super) fn generated_aliases(
    top: &tapa_ir::Task,
    vertices: &[Vertex],
    fifo_aliases: &[CoLocatedInstance],
    interfaces: &[(&MemoryInterface, ExpectedMemoryEndpoint)],
    control: Option<ControlInterface>,
    occurrences: &[TaskOccurrence],
) -> Result<Vec<CoLocatedInstance>, GraphError> {
    let mut occupied = OccupiedNames::declared(top, vertices, fifo_aliases)?;
    let mut aliases = Vec::new();
    let mut alias = |name, host| {
        aliases.push(CoLocatedInstance {
            name,
            host,
            apart_from: None,
        });
    };
    for &(interface, expected) in interfaces {
        let port = &interface.endpoint.top_port;
        for (channel, _) in interface.channel_widths.enabled_channels() {
            occupied.claim(
                axi_pipeline_instance_name(&interface.endpoint, channel),
                NameOwner::Axi(channel, port),
            )?;
        }
        if let Some(bridge) = interface.bridge_instance.as_deref() {
            // A bridge's local FIFO stays with the leaf. Only AXI crosses.
            occupied.claim(bridge, NameOwner::Bridge(port))?;
            alias(bridge.to_owned(), expected.task_vertex);
        }
    }

    let Some(control) = control else {
        return Ok(aliases);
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
    for (child, (_, _, instance)) in top.invocations().enumerate() {
        let canonical = &vertices[child].name;
        let local = local_controller_instance_name(canonical);
        occupied.claim(local.clone(), NameOwner::Local(canonical))?;
        alias(local, child);
        for channel in control_channels(instance) {
            occupied.claim(
                control_pipeline_instance_name(canonical, channel),
                NameOwner::Control(channel, canonical),
            )?;
        }
    }
    for scope in occurrences
        .iter()
        .filter(|o| o.parent.is_some() && o.flat_endpoint.is_none())
    {
        for name in [
            scope_controller_instance_name(&scope.global_name),
            local_controller_instance_name(&scope.global_name),
        ] {
            occupied.claim(name.clone(), NameOwner::Upper(&scope.global_name))?;
            alias(name, global);
        }
    }
    Ok(aliases)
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
            |name: &'a str, rtl: String, owner: NameOwner<'a>| -> Result<(), GraphError> {
                occupied.claim(name, owner)?;
                if name != rtl {
                    occupied.claim(rtl, owner)?;
                }
                Ok(())
            };
        for vertex in vertices {
            let name = &vertex.name;
            declare(
                name,
                sanitize_identifier_name(name),
                NameOwner::Vertex(vertex),
            )?;
        }
        for fifo in top.fifos.keys() {
            // Codegen rewrites only a final array index. XDC needs the exact
            // resulting spelling to be a legal Verilog identifier.
            let rtl = format!("{}_fifo", sanitize_array_name(fifo));
            if sanitize_identifier_name(&rtl) != rtl {
                return Err(GraphError::UnrepresentableStreamName {
                    fifo: fifo.clone(),
                    rtl,
                });
            }
            declare(fifo, rtl, NameOwner::Stream(fifo))?;
        }
        for alias in co_located {
            let name = &alias.name;
            // A FIFO's own co-location alias belongs to its stream.
            if !top.fifos.contains_key(name) {
                declare(name, sanitize_identifier_name(name), NameOwner::Alias(name))?;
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

fn validate_memory_interface_shape(
    interface: &MemoryInterface,
    expected: ExpectedMemoryEndpoint,
) -> Result<(), GraphError> {
    let AxiEndpoint {
        instance,
        port,
        top_port,
    } = &interface.endpoint;
    let unsupported = |detail| GraphError::UnsupportedMemoryInterface {
        port: top_port.clone(),
        detail,
    };
    if let Some(actual) = &interface.bridge_instance {
        if expected.child_category != tapa_ir::ArgCategory::AsyncMmap {
            return Err(unsupported(format!(
                "plain mmap endpoint `{instance}.{port}` cannot own an async bridge"
            )));
        }
        let stable = async_mmap_bridge_instance_name(top_port);
        if *actual != stable {
            return Err(unsupported(format!(
                "async bridge name `{actual}` does not match stable hierarchy `{stable}`"
            )));
        }
    }

    let widths = interface.channel_widths;
    let partial = |group| {
        unsupported(format!(
            "endpoint `{instance}.{port}` has a partial {group} channel group"
        ))
    };
    let read = widths.read_address != 0;
    let write = widths.write_address != 0;
    if read != (widths.read_data != 0) {
        return Err(partial("read"));
    }
    if write != (widths.write_data != 0) || write != (widths.write_response != 0) {
        return Err(partial("write"));
    }
    if interface.bridge_instance.is_none() && (!read || !write) {
        return Err(unsupported(format!(
            "direct compact M-AXI endpoint `{instance}.{port}` must expose all five channels"
        )));
    }
    Ok(())
}

/// Pair every physical interface with one declared endpoint. Validate the
/// complete set before reserving names or materializing placement vertices.
pub(super) fn matched_memory_interfaces<'a, 'g>(
    bindings: impl Iterator<Item = (usize, &'g Vertex, PortBinding<'g>)>,
    memory: &'a [MemoryInterface],
) -> Result<Vec<(&'a MemoryInterface, ExpectedMemoryEndpoint)>, GraphError> {
    let mut expected = Vec::new();
    for (task_vertex, vertex, binding) in bindings {
        let top = top_memory_port(&vertex.name, binding)?;
        let child_category = binding.argument.cat;
        let owner = ExpectedMemoryEndpoint {
            task_vertex,
            child_category,
        };
        expected.push((vertex.name.as_str(), binding.port_name, top, owner));
    }
    // A stable grouping retains declaration order for the diagnostic.
    // Only a shared memory needs a printable list of users.
    expected.sort_by_key(|&(_, _, top, _)| top);
    if let Some(shared) = expected
        .chunk_by(|a, b| a.2 == b.2)
        .find(|group| group.len() > 1)
    {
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
    expected.sort_unstable_by_key(|&(instance, port, top, _)| (instance, port, top));
    let mut provided = BTreeMap::new();
    for interface in memory {
        let AxiEndpoint {
            instance,
            port,
            top_port,
        } = &interface.endpoint;
        let key = (instance.as_str(), port.as_str(), top_port.as_str());
        if provided.insert(key, interface).is_some() {
            return Err(GraphError::DuplicateMemoryInterface {
                instance: instance.clone(),
                port: port.clone(),
            });
        }
    }
    let mut matched = Vec::with_capacity(expected.len());
    for (instance, port, top_port, binding) in expected {
        let Some(interface) = provided.remove(&(instance, port, top_port)) else {
            return Err(GraphError::MissingMemoryInterface {
                instance: instance.to_owned(),
                port: port.to_owned(),
                top_port: top_port.to_owned(),
            });
        };
        matched.push((interface, binding));
    }
    if let Some(interface) = provided.into_values().next() {
        let endpoint = &interface.endpoint;
        return Err(GraphError::UnknownMemoryInterface {
            instance: endpoint.instance.clone(),
            port: endpoint.port.clone(),
            top_port: endpoint.top_port.clone(),
        });
    }
    for &(interface, expected) in &matched {
        validate_memory_interface_shape(interface, expected)?;
    }
    Ok(matched)
}

fn top_memory_port<'g>(
    instance_name: &str,
    binding: PortBinding<'g>,
) -> Result<&'g str, GraphError> {
    let argument = binding.argument;
    let child_port = binding.port_name;
    let unsupported = |detail| GraphError::UnsupportedMemoryInterface {
        port: argument.name().unwrap_or(child_port).to_owned(),
        detail,
    };
    let Some(parent_port) = argument.name() else {
        return Err(unsupported(format!(
            "child endpoint `{instance_name}.{child_port}` binds a constant, \
                 not a top-level mmap"
        )));
    };
    let child = binding.port.ok_or_else(|| {
        unsupported(format!(
            "child endpoint `{instance_name}.{child_port}` has no port metadata"
        ))
    })?;
    let parent = binding
        .parent_port
        .ok_or_else(|| unsupported("top-level mmap port metadata is missing".to_owned()))?;
    if child.cat != argument.cat || parent.cat != tapa_ir::ArgCategory::Mmap {
        return Err(unsupported(format!(
                "child binding category `{}` must match child metadata `{}` and connect to a plain top mmap",
                argument.cat.as_str(),
                child.cat.as_str(),
            )));
    }
    child
        .cat
        .check_async_mmap_width(instance_name, child_port, child.width)
        .map_err(unsupported)?;
    if child.chan_count.is_some()
        || child.chan_size.is_some()
        || parent.chan_count.is_some()
        || parent.chan_size.is_some()
    {
        return Err(unsupported(
            "hierarchical mmap channels are not modeled".to_owned(),
        ));
    }

    Ok(parent_port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::fixtures::{
        async_mmap_graph, async_mmap_interface, control_memory_interface, design,
        distributed_control_graph, mmap_graph, vadd_graph, vadd_with_fifo,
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
    fn fifo_and_task_public_key_collision_fails_closed() {
        // Flattening globally names the stream `q` as `q_VecAdd`, which would
        // share one `regions` key with a task explicitly named `q_VecAdd`:
        // the co-location alias would silently overwrite that placement.
        let mut design = vadd_with_fifo("q");
        design
            .tasks
            .get_mut("VecAdd")
            .unwrap()
            .tasks
            .get_mut("B")
            .unwrap()[0]
            .name = Some("q_VecAdd".into());
        design.validate().expect("named consumer");
        let flat = tapa_ir::flatten(&design).expect("flatten");
        let error = FloorGraph::build(&flat).expect_err("stream named q_VecAdd must fail");
        assert!(
            matches!(error, GraphError::NameConflict { .. }),
            "got {error}"
        );
    }

    /// `sanitize_array_name` passes a malformed bracket expression through, so
    /// the emitted `{name}_fifo` instance would carry characters no Verilog
    /// identifier can. The XDC cell pattern sanitizes as an identifier and
    /// would then match nothing; reject the design instead.
    #[test]
    fn stream_name_that_cannot_become_an_identifier_fails_closed() {
        let design = vadd_with_fifo("q[bad]");
        let flat = tapa_ir::flatten(&design).expect("flatten");
        let error = FloorGraph::build(&flat).expect_err("unrepresentable stream name");
        assert!(
            matches!(
                error,
                GraphError::UnrepresentableStreamName { ref rtl, .. } if !rtl.contains('[')
                    || rtl.contains(']')
            ),
            "got {error}",
        );
        assert!(error.to_string().contains("legal identifier"), "{error}");
    }

    #[test]
    fn fifo_rtl_name_collision_with_task_name_fails_closed() {
        // A task `fifo_VecAdd_fifo` would be claimed by stream `fifo_VecAdd`'s
        // emitted `{sanitized}_fifo` hierarchy.
        let mut design = vadd_graph();
        design
            .tasks
            .get_mut("VecAdd")
            .unwrap()
            .tasks
            .get_mut("A")
            .unwrap()[0]
            .name = Some("fifo_VecAdd_fifo".into());
        design.validate().expect("named producer");
        let flat = tapa_ir::flatten(&design).expect("flatten");
        let error = FloorGraph::build(&flat).expect_err("task name fifo_VecAdd_fifo must fail");
        assert!(
            matches!(error, GraphError::NameConflict { .. }),
            "got {error}"
        );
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
                &std::collections::BTreeSet::new(),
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
        let flat = tapa_ir::flatten(&mmap_graph()).expect("flatten mmap graph");
        let error = FloorGraph::build(&flat).expect_err("binding is required");
        assert!(matches!(
            error,
            GraphError::MissingMemoryInterface {
                ref instance,
                ref port,
                ref top_port,
            } if instance == "Reader_0" && port == "data" && top_port == "mem"
        ));
    }
}
