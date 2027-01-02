//! Task definition types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::clock::ClockPeriod;
use crate::floorplan::Area;
use crate::instance::{Arg, TaskInstance};
use crate::interconnect::{EndpointRef, InterconnectDefinition};
use crate::port::{array_channel, channel_index, Port};
use crate::synth_target::SynthTarget;

/// Level of a task in the hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskLevel {
    Lower,
    Upper,
}

/// A `tapa analyze --aie-location TASK:COL,ROW[,INSTANCE]` tile pin of an
/// AI Engine leaf task; `instance` picks one invocation of a task invoked
/// several times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AieLocation {
    /// Tile column.
    pub col: u32,
    /// Tile row.
    pub row: u32,
    /// Zero-based index among this task's kernels in [`crate::AiePartition`]
    /// order, including invocations under different parent instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<u32>,
}

/// A single task in the unified task graph.
///
/// The tapacc output and the post-synthesis design share this one type:
/// analyze emits the structural fields, synth populates the post-synthesis
/// annotation block (`clock_period`, `self_area`, `total_area`) in place,
/// and report reads them back. The annotations are absent in tapacc output
/// and omitted from the wire form until populated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Task level: `"lower"` (leaf) or `"upper"` (composite).
    #[serde(deserialize_with = "crate::error::label")]
    pub level: TaskLevel,
    /// The rewritten translation units this task compiles, as paths
    /// relative to the work dir's `rewritten/` source tree. An AI Engine
    /// kernel includes the one unit that owns its entry point. HLS compiles
    /// every unit in input order with the task's guard define.
    pub srcs: Vec<String>,
    /// Include directories for this task's sources, relative to the
    /// same tree; an empty string is the tree root.
    pub include_dirs: Vec<String>,
    /// The task's variant guard macro(s), e.g. `TAPA_TASK_DEF_<key>`;
    /// the mirrored tree compiles once per task with exactly its define
    /// set.
    pub defines: Vec<String>,
    /// An AI Engine top with rings: the guard of its PL kernel's HLS stub
    /// in the same sources, built where only PL drives the graph (a
    /// VCK5000); empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pl_kernel_defines: Vec<String>,
    /// Qualified C++ spelling emitted by `tapacc`, including template arguments.
    pub readable_name: String,
    /// AI Engine call spelling when frame lowering creates a concrete entry
    /// or template argument types need global qualification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aie_entry: Option<String>,
    /// Per-task synthesis policy (`"hls"` / `"ignore"` / `"aie"`).
    #[serde(deserialize_with = "crate::error::label")]
    pub synth: SynthTarget,
    /// AI Engine tile pins (`tapa analyze --aie-location`); empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aie_location: Vec<AieLocation>,
    /// AI Engine leaf tasks: the bytes of the body's local variables, which
    /// the kernel keeps on its stack. `None` when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aie_stack_bytes: Option<u32>,
    /// External ports / interface definitions.
    #[serde(default)]
    pub ports: Vec<Port>,
    /// Child task instantiations (upper tasks only).
    /// Maps task definition name → list of instantiations.
    #[serde(default, deserialize_with = "crate::error::named_map")]
    pub tasks: BTreeMap<String, Vec<TaskInstance>>,
    /// FIFO / interconnect definitions (upper tasks only).
    #[serde(default, deserialize_with = "crate::error::named_map")]
    pub fifos: BTreeMap<String, InterconnectDefinition>,
    /// Achieved clock-period estimate, as HLS reported it. `None` until a
    /// synthesis step measures it — including for `synth: ignore` tasks,
    /// which HLS never sees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_period: Option<ClockPeriod>,
    /// This task's own area, as HLS reported it. Post-synthesis; `None`
    /// until a synthesis step annotates it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "measured_area"
    )]
    pub self_area: Option<Area>,
    /// This task's area including every instantiated descendant. Post-
    /// synthesis; `None` until out-of-context synthesis measures it, and
    /// while `None` consumers derive it from `self_area` instead.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "measured_area"
    )]
    pub total_area: Option<Area>,
}

/// A child definition name, the invocation's index under that name and the instance.
pub type Invocation<'g> = (&'g str, usize, &'g TaskInstance);

/// Depth-first preorder over the calls in each scope. A visitor descends
/// by supplying the child scope and its calls, in graph or source order.
pub(crate) fn visit_instances<I: Iterator, S, E>(
    calls: I,
    root: S,
    mut visit: impl FnMut(&mut S, I::Item) -> Result<Option<(I, S)>, E>,
) -> Result<(), E> {
    // A single path needs no saved scopes. Keep the nearest pending
    // sibling here and allocate only for branches within branches.
    let mut pending = Vec::new();
    let mut parent = None;
    let mut frame = (calls.peekable(), root);
    loop {
        while let Some(call) = frame.0.next() {
            if let Some((calls, scope)) = visit(&mut frame.1, call)? {
                if frame.0.peek().is_some() {
                    pending.extend(parent.replace(frame));
                }
                frame = (calls.peekable(), scope);
            }
        }
        let Some(previous) = parent else {
            return Ok(());
        };
        frame = previous;
        parent = pending.pop();
    }
}

impl Task {
    /// Upper PL shells replace address arguments with generated controls.
    /// Leaf interfaces retain their own declared or synthesized pins.
    /// Only the kernel uses its flow target. Nested tasks use direct HLS.
    #[must_use]
    pub fn control_names(&self, target: crate::Target) -> crate::port::ControlNames<'_> {
        match self.level {
            TaskLevel::Upper => crate::port::ControlNames::of_ports(&self.ports, target),
            TaskLevel::Lower => crate::port::ControlNames::default(),
        }
    }

    /// Copy a task whose implementation will be rebuilt. Instantiations and
    /// FIFOs can dwarf the interface and both depend on the new hierarchy.
    pub(crate) fn clone_interface(&self) -> Self {
        Self {
            level: self.level,
            srcs: self.srcs.clone(),
            include_dirs: self.include_dirs.clone(),
            defines: self.defines.clone(),
            pl_kernel_defines: self.pl_kernel_defines.clone(),
            readable_name: self.readable_name.clone(),
            aie_entry: self.aie_entry.clone(),
            synth: self.synth,
            aie_location: self.aie_location.clone(),
            aie_stack_bytes: self.aie_stack_bytes,
            ports: self.ports.clone(),
            tasks: BTreeMap::new(),
            fifos: BTreeMap::new(),
            clock_period: self.clock_period,
            self_area: self.self_area,
            total_area: self.total_area,
        }
    }

    /// Nonempty invocation lists in definition order. A zero-argument
    /// call is an invocation, while an empty list has no hardware instance.
    pub fn call_groups(&self) -> impl Iterator<Item = (&String, &Vec<TaskInstance>)> {
        self.tasks.iter().filter(|(_, calls)| !calls.is_empty())
    }

    pub(crate) fn children(&self) -> impl Iterator<Item = &String> {
        self.call_groups().map(|(name, _)| name)
    }

    /// Resolve one child in the same order as [`Self::invocations`].
    #[must_use]
    pub fn invocation(&self, endpoint: &EndpointRef) -> Option<Invocation<'_>> {
        self.invocation_at(&endpoint.0, endpoint.1)
    }

    /// Resolve a child definition and its invocation index in this task.
    #[must_use]
    pub fn invocation_at(&self, definition: &str, index: u32) -> Option<Invocation<'_>> {
        let (child, calls) = self.tasks.get_key_value(definition)?;
        let index = usize::try_from(index).ok()?;
        Some((child, index, calls.get(index)?))
    }

    /// Each invocation in graph order, indexed within its child definition.
    pub fn invocations(&self) -> impl Iterator<Item = Invocation<'_>> {
        self.tasks.iter().flat_map(|(child, instances)| {
            instances
                .iter()
                .enumerate()
                .map(move |(index, instance)| (child.as_str(), index, instance))
        })
    }

    /// Each binding as (invocation, child port, argument),
    /// in definition, instance and port order.
    pub fn arguments(&self) -> impl Iterator<Item = (Invocation<'_>, &str, &Arg)> {
        self.invocations().flat_map(|call @ (_, _, instance)| {
            instance
                .args
                .iter()
                .map(move |(port, arg)| (call, port.as_str(), arg))
        })
    }

    /// Build a lookup for repeated [`Self::port`] queries. Exact declarations
    /// win over indexed stream channels, including an expanded memory port
    /// whose name already has an index.
    pub fn indexed_ports<'a>(&'a self) -> impl Fn(&str) -> Option<&'a Port> {
        let ports = self.sorted_ports();
        move |name| resolve_binding(name, |key| exact(&ports, key)).map(|((), p, _)| p)
    }

    // Source positions are implicit in references into this task's ports.
    // Only kernel bindings need a separate argument number.
    fn sorted_ports(&self) -> PortMap<'_> {
        port_map(self.ports.iter().map(|port| ((), port)))
    }

    /// Resolve an instance's port name to its declaration. Exact declarations
    /// win (notably the expanded ports of `mmaps`); otherwise `name[index]`
    /// resolves an in-range channel of an `istreams` / `ostreams` declaration.
    #[must_use]
    pub fn port(&self, name: &str) -> Option<&Port> {
        resolve_port(name, |key| self.ports.iter().find(|port| port.name == key))
    }
}

/// One entry per declaration, without expanding individual array channels.
#[derive(Default)]
pub struct PortDeclarations<'g> {
    by_name: BTreeMap<&'g str, PortMap<'g>>,
    pub(crate) tasks: Option<&'g BTreeMap<String, Task>>,
}

impl<'g> PortDeclarations<'g> {
    /// Index each task's declarations once, keeping the first exact spelling.
    pub fn of_tasks(tasks: &'g BTreeMap<String, Task>) -> Self {
        let mut ports = Self::default();
        for (name, task) in tasks {
            ports.add(name, task);
        }
        ports.tasks = Some(tasks);
        ports
    }

    /// Keep the first declaration and report the first duplicate in source order.
    pub(crate) fn add(&mut self, name: &'g str, task: &'g Task) -> Option<(usize, &'g Port)> {
        if task.ports.is_empty() {
            return None;
        }
        let ports = task.sorted_ports();
        let duplicate = ports
            .array_windows()
            .filter(|[a, b]| a.1.name == b.1.name)
            .map(|[_, ((), p)]| (task.ports.element_offset(p).expect("indexed port"), *p))
            .min_by_key(|p| p.0);
        self.by_name.insert(name, ports);
        duplicate
    }

    /// Lookup by declaration name, including expanded memory ports.
    pub fn exact(&self, task: &str, name: &str) -> Option<&'g Port> {
        exact(self.by_name.get(task)?, name).map(|((), p)| p)
    }

    /// As with [`Task::port`], an indexed stream can refer to its base port.
    pub fn port(&self, task: &str, name: &str) -> Option<&'g Port> {
        resolve_port(name, |key| self.exact(task, key))
    }
}

/// Resolve a logical binding to its kernel argument number, given the
/// first number of each declaration. Storage is per port, even for a
/// sparse selection from a large stream array.
pub fn kernel_arg_index<'p>(
    args: impl Iterator<Item = (u32, &'p Port)>,
) -> impl Fn(&str) -> Option<u32> + 'p {
    let ports = port_map(args);
    move |name| {
        let (start, _, channel) = resolve_binding(name, |key| exact(&ports, key))?;
        start.checked_add(channel)
    }
}

type PortMap<'g, T = ()> = Vec<(T, &'g Port)>;

// Keep the first declaration, including in unchecked graphs.
fn port_map<'g, T>(ports: impl Iterator<Item = (T, &'g Port)>) -> PortMap<'g, T> {
    let mut ports: Vec<_> = ports.collect();
    ports.sort_by_key(|&(_, p)| p.name.as_str());
    ports
}

fn exact<'g, T: Copy>(ports: &[(T, &'g Port)], name: &str) -> Option<(T, &'g Port)> {
    let i = ports.partition_point(|(_, p)| p.name.as_str() < name);
    ports.get(i).copied().filter(|(_, p)| p.name == name)
}

fn resolve_port<'g>(name: &str, find: impl Fn(&str) -> Option<&'g Port>) -> Option<&'g Port> {
    resolve_binding(name, |key| find(key).map(|port| ((), port))).map(|((), port, _)| port)
}

fn resolve_binding<'g, T>(
    name: &str,
    find: impl Fn(&str) -> Option<(T, &'g Port)>,
) -> Option<(T, &'g Port, u32)> {
    if let Some((key, port)) = find(name) {
        return Some((key, port, 0));
    }
    let (base, index, "") = array_channel(name)? else {
        return None;
    };
    let index = channel_index(index)?;
    let (key, port) = find(base)?;
    (index < port.stream_channels()?).then_some((key, port, index))
}

/// An empty object has no measurements. Once a count is present, including
/// an explicit zero, apply the same field and default rules as every Area.
fn measured_area<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Area>, D::Error> {
    #[derive(Deserialize)]
    struct Counts(#[serde(deserialize_with = "crate::error::named_map")] BTreeMap<String, u64>);

    match Option::<Counts>::deserialize(de)? {
        Some(Counts(fields)) if !fields.is_empty() => {
            Area::deserialize(serde::de::value::MapDeserializer::new(fields.into_iter())).map(Some)
        }
        _ => Ok(None),
    }
}
