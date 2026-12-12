//! Shared validation for every `FloorGraph` build mode: sanitized-name
//! collision rejection, generated-RTL name reservation, memory-binding
//! expectations, and interface-shape checks.

use std::borrow::Cow;
use std::collections::{btree_map::Entry, BTreeMap, HashMap};

use tapa_ir::port::{sanitize_array_name, sanitize_identifier_name};
use tapa_ir::transforms::FlatProjection;
use tapa_ir::{
    async_mmap_bridge_instance_name, axi_pipeline_instance_name, control_pipeline_instance_name,
    global_controller_instance_name, local_controller_instance_name,
    scope_controller_instance_name, AxiEndpoint, PortBinding,
};

use super::{child_instance, control_channels};
use crate::graph::floor_graph::{
    CoLocatedInstance, ControlInterface, ExpectedMemoryEndpoint, GraphError, MemoryInterface,
    Vertex, CONTROL_S_AXI_INSTANCE,
};

/// Claim every placement and RTL name once, before adding generated aliases.
/// Only a graph with distributed control needs the global controller aliases.
pub(super) fn reserve_rtl_names(
    top: &tapa_ir::Task,
    vertices: &[Vertex],
    fifo_aliases: &[CoLocatedInstance],
    interfaces: &[(&MemoryInterface, ExpectedMemoryEndpoint)],
    control: Option<ControlInterface>,
    projection: Option<&FlatProjection>,
) -> Result<Option<Vec<String>>, GraphError> {
    let mut occupied = OccupiedNames::declared(top, vertices, fifo_aliases)?;
    for &(interface, _) in interfaces {
        for (channel, _) in interface.channel_widths.enabled_channels() {
            occupied.generate(
                axi_pipeline_instance_name(&interface.endpoint, channel),
                format!(
                    "{channel:?} AXI pipeline for `{}`",
                    interface.endpoint.top_port
                ),
            )?;
        }
        if let Some(bridge) = &interface.bridge_instance {
            occupied.generate(
                bridge.clone(),
                format!("async mmap bridge for `{}`", interface.endpoint.top_port),
            )?;
        }
    }

    let Some(control) = control else {
        return Ok(None);
    };
    // The memory pass has now established each bridge as an RTL alias.
    for name in interfaces
        .iter()
        .filter_map(|(m, _)| m.bridge_instance.as_deref())
    {
        *occupied.0.get_mut(name).expect("reserved bridge") = NameOwner::Alias(name);
    }
    occupied.generate(
        global_controller_instance_name().to_string(),
        "global controller",
    )?;
    let mut aliases = Vec::new();
    if control.has_s_axi_control {
        occupied.generate(CONTROL_S_AXI_INSTANCE.to_string(), "S-AXI control block")?;
        aliases.push(CONTROL_S_AXI_INSTANCE.to_string());
    }
    for (_, canonical, _, instance) in top.invocations().map(child_instance) {
        occupied.generate(
            local_controller_instance_name(&canonical),
            format!("local controller for `{canonical}`"),
        )?;
        for channel in control_channels(instance) {
            occupied.generate(
                control_pipeline_instance_name(&canonical, channel),
                format!("{channel:?} pipeline for `{canonical}`"),
            )?;
        }
    }
    if let Some(projection) = projection {
        for scope in projection
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.parent.is_some() && occurrence.flat_endpoint.is_none())
        {
            for name in [
                scope_controller_instance_name(&scope.global_name),
                local_controller_instance_name(&scope.global_name),
            ] {
                occupied.generate(
                    name.clone(),
                    format!("upper controller for `{}`", scope.global_name),
                )?;
                aliases.push(name);
            }
        }
    }
    Ok(Some(aliases))
}

/// Placement, RTL and XDC share one namespace. Borrow the logical identity
/// and render a diagnostic only when two different owners claim a spelling.
#[derive(Clone, PartialEq, Eq)]
enum NameOwner<'a> {
    Vertex(&'a Vertex),
    Stream(&'a str),
    Alias(&'a str),
    Generated(String),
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
                occupied.claim(Cow::Borrowed(name), owner.clone())?;
                if name != rtl {
                    occupied.claim(Cow::Owned(rtl), owner)?;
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

    fn generate(&mut self, name: String, owner: impl Into<String>) -> Result<(), GraphError> {
        self.claim(Cow::Owned(name), NameOwner::Generated(owner.into()))
    }

    /// Declarations may use a single spelling for both logical and RTL
    /// identity. A generated name must always be fresh.
    fn claim(&mut self, name: Cow<'a, str>, owner: NameOwner<'a>) -> Result<(), GraphError> {
        match self.0.entry(name) {
            Entry::Occupied(entry) if matches!(owner, NameOwner::Generated(_)) => {
                Err(GraphError::GeneratedNameCollision {
                    generated: entry.key().to_string(),
                    existing: entry.get().description(),
                })
            }
            Entry::Occupied(entry) if entry.get() != &owner => {
                Err(entry.get().conflict(&owner, entry.key().to_string()))
            }
            Entry::Occupied(_) => Ok(()),
            Entry::Vacant(entry) => {
                entry.insert(owner);
                Ok(())
            }
        }
    }
}

impl NameOwner<'_> {
    fn conflict(&self, other: &Self, name: String) -> GraphError {
        match (self, other) {
            (Self::Vertex(a), Self::Vertex(b)) if a.materialize && b.materialize => {
                GraphError::SanitizedNameCollision {
                    first: a.name.clone(),
                    second: b.name.clone(),
                    sanitized: name,
                }
            }
            _ => GraphError::NameConflict {
                name,
                first: self.description(),
                second: other.description(),
            },
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Vertex(vertex) => format!("placement vertex `{}`", vertex.name),
            Self::Stream(name) => format!("stream `{name}`"),
            Self::Alias(name) => format!("co-located RTL instance `{name}`"),
            Self::Generated(owner) => owner.clone(),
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
    bindings: impl Iterator<Item = PortBinding<'g>>,
    task_endpoints: &HashMap<tapa_ir::EndpointRef, usize>,
    memory: &'a [MemoryInterface],
) -> Result<Vec<(&'a MemoryInterface, ExpectedMemoryEndpoint)>, GraphError> {
    let expected = expected_memory_interfaces(bindings, task_endpoints)?;
    let mut provided = BTreeMap::new();
    for interface in memory {
        let endpoint = &interface.endpoint;
        if provided.insert(endpoint, interface).is_some() {
            return Err(GraphError::DuplicateMemoryInterface {
                instance: endpoint.instance.clone(),
                port: endpoint.port.clone(),
            });
        }
    }
    let mut matched = Vec::with_capacity(expected.len());
    for (endpoint, binding) in expected {
        let Some(interface) = provided.remove(&endpoint) else {
            return Err(GraphError::MissingMemoryInterface {
                instance: endpoint.instance,
                port: endpoint.port,
                top_port: endpoint.top_port,
            });
        };
        matched.push((interface, binding));
    }
    if let Some(endpoint) = provided.into_keys().next() {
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

fn expected_memory_interfaces<'g>(
    bindings: impl Iterator<Item = PortBinding<'g>>,
    task_endpoints: &HashMap<tapa_ir::EndpointRef, usize>,
) -> Result<BTreeMap<AxiEndpoint, ExpectedMemoryEndpoint>, GraphError> {
    let mut expected = BTreeMap::new();
    let mut top_port_users = BTreeMap::<&str, Vec<String>>::new();

    for binding in bindings {
        let argument = binding.argument;
        if !argument.cat.is_mmap_like() {
            continue;
        }
        let (definition, instance_name, endpoint_index, _) = child_instance(binding.invocation);
        let task_vertex = *task_endpoints
            .get(&tapa_ir::EndpointRef(definition.to_owned(), endpoint_index))
            .ok_or_else(|| GraphError::MissingTaskDef(definition.to_owned()))?;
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
        if child.chan_count.is_some()
            || child.chan_size.is_some()
            || parent.chan_count.is_some()
            || parent.chan_size.is_some()
        {
            return Err(unsupported(
                "hierarchical mmap channels are not modeled".to_owned(),
            ));
        }

        top_port_users
            .entry(parent_port)
            .or_default()
            .push(format!("{instance_name}.{child_port}"));
        expected.insert(
            AxiEndpoint {
                instance: instance_name,
                port: child_port.to_owned(),
                top_port: parent_port.to_owned(),
            },
            ExpectedMemoryEndpoint {
                task_vertex,
                child_category: child.cat,
            },
        );
    }

    if let Some((top_port, users)) = top_port_users
        .into_iter()
        .find(|(_, users)| users.len() > 1)
    {
        return Err(GraphError::UnsupportedMemoryInterface {
            port: top_port.to_owned(),
            detail: format!("shared by {} child endpoints", users.join(", ")),
        });
    }
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::floor_graph::FloorGraph;
    use crate::graph::query::tests::{
        async_mmap_graph, async_mmap_interface, control_memory_interface,
        distributed_control_graph, mmap_graph, vadd_graph,
    };
    use tapa_ir::TaskGraph;

    #[test]
    fn ambiguous_names_are_rejected_without_control_too() {
        let cases = [
            (
                serde_json::json!({
                    "A": [{"name":"same","args":{}}, {"name":"same","args":{}}]
                }),
                "duplicate flattened instance canonical name",
            ),
            (
                serde_json::json!({
                    "A": [{"name":"same#name","args":{}}, {"name":"same?name","args":{}}]
                }),
                "both sanitize to RTL name",
            ),
        ];
        for (tasks, expected) in cases {
            let mut value = serde_json::to_value(vadd_graph()).expect("serialize graph");
            value["tasks"]["VecAdd"]["tasks"] = tasks;
            value["tasks"]["VecAdd"]["fifos"] = serde_json::json!({});
            let design = TaskGraph::from_json(&value.to_string()).expect("parse case");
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
        let mut value = serde_json::to_value(vadd_graph()).expect("serialize graph");
        value["tasks"]["VecAdd"]["fifos"] = serde_json::json!({
            "q": {"depth": 2, "consumed_by": ["B", 0], "produced_by": ["A", 0]}
        });
        value["tasks"]["VecAdd"]["tasks"]["A"][0]["args"] =
            serde_json::json!({"out": {"arg": "q", "cat": "ostream"}});
        value["tasks"]["VecAdd"]["tasks"]["B"][0]["name"] =
            serde_json::Value::String("q_VecAdd".to_string());
        value["tasks"]["VecAdd"]["tasks"]["B"][0]["args"] =
            serde_json::json!({"in": {"arg": "q", "cat": "istream"}});
        let design = TaskGraph::from_json(&value.to_string()).expect("parse");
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
        let mut value = serde_json::to_value(vadd_graph()).expect("serialize graph");
        value["tasks"]["VecAdd"]["fifos"] = serde_json::json!({
            "q[bad]": {"depth": 2, "consumed_by": ["B", 0], "produced_by": ["A", 0]}
        });
        value["tasks"]["VecAdd"]["tasks"]["A"][0]["args"] =
            serde_json::json!({"out": {"arg": "q[bad]", "cat": "ostream"}});
        value["tasks"]["VecAdd"]["tasks"]["B"][0]["args"] =
            serde_json::json!({"in": {"arg": "q[bad]", "cat": "istream"}});
        let design = TaskGraph::from_json(&value.to_string()).expect("parse");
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
        let mut value = serde_json::to_value(vadd_graph()).expect("serialize graph");
        value["tasks"]["VecAdd"]["tasks"]["A"][0]["name"] =
            serde_json::Value::String("fifo_VecAdd_fifo".to_string());
        let design = TaskGraph::from_json(&value.to_string()).expect("parse");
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
                    "A": [{"name":"same","args":{}}, {"name":"same","args":{}}]
                }),
                "duplicate flattened instance canonical name",
            ),
            (
                serde_json::json!({
                    "A": [{"name":"same#name","args":{}}, {"name":"same?name","args":{}}]
                }),
                "both sanitize to RTL name",
            ),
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
        for (tasks, expected) in cases {
            let mut value = serde_json::to_value(vadd_graph()).expect("serialize graph");
            value["tasks"]["VecAdd"]["tasks"] = tasks;
            value["tasks"]["VecAdd"]["fifos"] = serde_json::json!({});
            let mut empty = value["tasks"]["VecAdd"].clone();
            empty["tasks"] = serde_json::json!({});
            value["tasks"]["Empty"] = empty;
            let design = TaskGraph::from_json(&value.to_string()).expect("parse case");
            let projection =
                tapa_ir::transforms::flatten_with_origins(&design).expect("projection");
            let error = FloorGraph::build_with_projection(
                &projection,
                &[],
                &std::collections::BTreeSet::new(),
                Some(ControlInterface::default()),
                None,
            )
            .expect_err("invalid control graph");
            assert!(error.to_string().contains(expected), "{error}");
        }

        let mut value = serde_json::to_value(distributed_control_graph()).expect("serialize graph");
        value["tasks"]["Top"]["tasks"]["Ticker"][0]["args"] = serde_json::json!({});
        let design = TaskGraph::from_json(&value.to_string()).expect("parse missing scalar");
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
    fn async_bridge_name_collision_fails_closed() {
        let flat = tapa_ir::flatten(&async_mmap_graph("mem__m_axi")).expect("flatten");
        let error = FloorGraph::build_with_memory(
            &flat,
            &[async_mmap_interface("mem__m_axi", true, false)],
        )
        .expect_err("generated bridge must not alias its task");

        assert!(matches!(
            error,
            GraphError::GeneratedNameCollision { ref generated, .. }
                if generated == "mem__m_axi"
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
