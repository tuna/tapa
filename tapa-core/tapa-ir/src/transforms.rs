//! Task-graph transforms: hierarchy flattening and global naming.
//!
//! - [`flatten`] lifts every leaf-task instance under the
//!   top task while preserving FIFO connectivity and global names.
//! - [`flatten_with_origins`] also retains original instance ownership as
//!   typed references for control lowering, without copying invocation policy.
//! - `expand` inlines one child definition at a time for the AI Engine partition.

#[cfg(test)]
mod tests;

use std::borrow::{Borrow, Cow};
use std::collections::{btree_map::Entry, BTreeMap, HashSet};

use crate::graph::TaskGraph;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, InterconnectDefinition};
use crate::port::{private_prefix, rtl_array_name, rtl_identifier, sanitize_identifier_name};
use crate::task::{visit_instances, Task, TaskLevel};

/// Index of one original task occurrence in [`FlatProjection::occurrences`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OccurrenceId(pub usize);

/// One original task occurrence and its corresponding physical identity.
///
/// The original graph owns every invocation's arguments and step. References
/// here identify that invocation within its original parent occurrence, so
/// repeated upper-task instances keep separate controller ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOccurrence {
    /// Original owner and its local invocation. Only the top has none.
    pub source: Option<(OccurrenceId, EndpointRef)>,
    /// Global scope name for an upper task, or canonical flat leaf name.
    pub global_name: String,
    /// Leaf index under the same task definition in the flattened top.
    pub flat_index: Option<u32>,
}

impl TaskOccurrence {
    /// The two controllers placed at the root for a nested upper task.
    #[must_use]
    pub fn scope_controllers(&self) -> Option<[String; 2]> {
        (self.source.is_some() && self.flat_index.is_none()).then(|| {
            [
                crate::scope_controller_instance_name(&self.global_name),
                crate::local_controller_instance_name(&self.global_name),
            ]
        })
    }

    /// Definition shared by the original invocation and its flat endpoint.
    #[must_use]
    pub fn definition(&self) -> &str {
        self.source
            .as_ref()
            .map_or(&self.global_name, |(_, endpoint)| &endpoint.0)
    }
}

/// A transient flat datapath with references to the original control scopes.
///
/// Occurrence zero is the original top. This projection is derived from one
/// original graph and must be resolved against that graph; it is not persisted
/// or edited as a second semantic graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatProjection {
    /// Leaf-task instances and globally named FIFOs for physical planning.
    pub flat: TaskGraph,
    /// Original occurrences in preorder, including upper tasks and leaves.
    pub occurrences: Vec<TaskOccurrence>,
}

impl FlatProjection {
    /// Resolve an occurrence's original task definition.
    #[must_use]
    pub fn source_task<'g>(
        &self,
        graph: &'g TaskGraph,
        occurrence: OccurrenceId,
    ) -> Option<&'g Task> {
        graph
            .tasks
            .get(self.occurrences.get(occurrence.0)?.definition())
    }

    /// Resolve an occurrence's invocation in its original owner's scope.
    ///
    /// The top has no invocation. The returned arguments are scope-local;
    /// flattening's substituted leaf arguments do not replace these bindings.
    pub fn source_invocation<'g>(
        &self,
        graph: &'g TaskGraph,
        occurrence: OccurrenceId,
    ) -> Option<&'g TaskInstance> {
        let (owner, source) = self.occurrences.get(occurrence.0)?.source.as_ref()?;
        let parent = self.source_task(graph, *owner)?;
        parent.invocation(source).map(|(_, _, call)| call)
    }
}

/// Error type for graph transforms.
#[derive(Debug, thiserror::Error)]
pub enum TransformError {
    /// The top task referenced by `graph.top` is not present in `tasks`.
    #[error("graph is missing the top task `{0}`")]
    MissingTop(String),

    /// The top task is `lower`; flattening requires an upper top.
    #[error("top task `{0}` is a leaf; cannot transform")]
    TopIsLeaf(String),

    /// Distinct FIFO declarations collapse to one name after flattening.
    #[error("multiple FIFO declarations flatten to `{0}`")]
    FifoNameCollision(String),

    /// Invalid hierarchy or insufficient space for the expanded task instances.
    #[error("{0}")]
    Hierarchy(String),

    /// Inlining would change when a task runs: a sequential invoke orders
    /// its task against its siblings, which the parent's scope cannot keep.
    #[error("cannot inline the upper task `{task}` into `{parent}`: {reason}")]
    Inline {
        parent: String,
        task: String,
        reason: String,
    },
}

type ExpansionCounts<'g> = BTreeMap<&'g str, (&'g Task, u64)>;

/// Count the instances lifted into one owner before materializing them.
/// In reverse postorder every caller contributes its multiplicity before
/// its callees. Only children kept in that scope need global indices.
pub(crate) fn expansion_counts<'g>(
    graph: &'g TaskGraph,
    owner: &'g str,
    expand: impl Fn(&str, &Task) -> bool,
) -> Result<ExpansionCounts<'g>, TransformError> {
    let mut order = Vec::new();
    let (mut counts, _) = graph
        .summarize_over([owner], Task::children, None, |name, task, _| {
            order.push(name);
            Ok::<_, crate::ParseError>((task, u64::from(name == owner)))
        })
        .map_err(|error| TransformError::Hierarchy(error.to_string()))?;
    for name in order.into_iter().rev() {
        let (task, copies) = counts[name];
        if copies == 0 {
            continue;
        }
        if name != owner && !expand(name, task) {
            EndpointRef::checked_index(name, copies - 1).map_err(TransformError::Hierarchy)?;
            continue;
        }
        for (child, calls) in task.call_groups() {
            let calls = calls.len() as u64;
            EndpointRef::checked_index(child, calls - 1).map_err(TransformError::Hierarchy)?;
            let (_, count) = counts
                .get_mut(child.as_str())
                .ok_or_else(|| TransformError::MissingTop(child.clone()))?;
            // Any overflow is already beyond every representable index.
            *count = count.saturating_add(copies.saturating_mul(calls));
        }
    }
    Ok(counts)
}

fn flat_definitions(graph: &TaskGraph) -> Result<(usize, ExpansionCounts<'_>), TransformError> {
    let counts = expansion_counts(graph, &graph.top, |_, task| task.level == TaskLevel::Upper)?;
    let total = counts.values().fold(0_usize, |total, &(_, copies)| {
        total.saturating_add(usize::try_from(copies).unwrap_or(usize::MAX))
    });
    std::alloc::Layout::array::<TaskOccurrence>(total).map_err(|_| {
        TransformError::Hierarchy("too many task occurrences to flatten the hierarchy".into())
    })?;
    Ok((total, counts))
}

// A compact hierarchy may be representable but too large to materialize.
pub(crate) fn instance_list<T>(count: usize) -> Result<Vec<T>, TransformError> {
    let mut list = Vec::new();
    list.try_reserve_exact(count).map_err(|_| {
        TransformError::Hierarchy(format!("cannot allocate space for {count} task instances"))
    })?;
    Ok(list)
}

/// Build a fresh [`TaskGraph`] with all leaf-task instances re-parented
/// under the top task.
///
/// Each leaf and its FIFO connections are rewritten into the top task's scope.
/// Generated PL movers remain definitions until PL projection invokes them.
/// See [`flatten_with_origins`] for the checks on the result.
pub fn flatten(graph: &TaskGraph) -> Result<TaskGraph, TransformError> {
    Ok(flatten_with_origins(graph)?.flat)
}

/// Flatten the datapath while retaining original per-occurrence ownership.
///
/// Original invocation references preserve every ancestor's argument binding
/// boundary and detach/join policy. Physical leaf endpoints are recorded in
/// the same traversal that assigns their flat indices and global names.
///
/// # Errors
/// Reject missing definitions, a leaf top, a leaf invoking children, a cyclic
/// hierarchy, a missing reference for a bound internal FIFO end, unrepresentable
/// occurrence indices, allocation failure for the instance lists, and
/// distinct FIFOs with the same logical flat name.
pub fn flatten_with_origins(graph: &TaskGraph) -> Result<FlatProjection, TransformError> {
    let top_name = &graph.top;
    let top_def = graph
        .tasks
        .get(top_name)
        .ok_or_else(|| TransformError::MissingTop(top_name.clone()))?;
    if top_def.level == TaskLevel::Lower {
        return Err(TransformError::TopIsLeaf(top_name.clone()));
    }

    // The same counts that check endpoint indices size the output lists.
    // Movers need definitions here, but PL projection supplies their calls.
    let (total, counts) = flat_definitions(graph)?;
    let mut occurrences = instance_list(total)?;
    let mut new_tasks = BTreeMap::new();
    let mut top = top_def.clone_interface();
    for (&name, &(task, copies)) in &counts {
        if copies == 0 || task.level != TaskLevel::Lower {
            continue;
        }
        let count = usize::try_from(copies).expect("fits the checked occurrence total");
        top.tasks.insert(name.to_owned(), instance_list(count)?);
        for (leaf, def) in std::iter::once((name, task)).chain(graph.movers(task)) {
            if def.level == TaskLevel::Lower {
                new_tasks
                    .entry(leaf.to_owned())
                    .or_insert_with(|| def.clone());
            }
        }
    }
    occurrences.push(TaskOccurrence {
        source: None,
        global_name: top_name.clone(),
        flat_index: None,
    });
    let qualify = |path: &str, name: &str| [name, "_", path].concat();
    let resolve = lift_fifos(top_def, &mut top.fifos, top_name, true, qualify)?;
    visit_instances(
        top_def.invocations(),
        (OccurrenceId(0), resolve, BTreeMap::<&str, Arg>::new()),
        |(owner, resolve, bindings), (child, index, instance)| {
            let checked = |i| u32::try_from(i).expect("flat_definitions checked endpoint indices");
            let at_top = *owner == OccurrenceId(0);
            let path = &occurrences[owner.0].global_name;
            let global = |name: &str| resolve(path, name);
            let (global_name, flat_index, next) = if let Some(leaves) = top.tasks.get_mut(child) {
                // Only explicit names nested below the top need a scope.
                let leaf = TaskInstance {
                    name: instance.explicit_name().map(|name| {
                        if at_top {
                            name.to_owned()
                        } else {
                            qualify(path, name)
                        }
                    }),
                    args: scoped_args(instance, global, bindings),
                    ..*instance
                };
                let index = leaves.len();
                let name = leaf.canonical_name(child, index).into_owned();
                leaves.push(leaf);
                (name, Some(checked(index)), None)
            } else {
                let def = counts[child].0;
                let args = scoped_args(instance, global, bindings);
                let path = qualify(path, &instance.canonical_name(child, index));
                let resolve = lift_fifos(def, &mut top.fifos, &path, false, qualify)?;
                let id = OccurrenceId(occurrences.len());
                (path, None, Some((def.invocations(), (id, resolve, args))))
            };
            occurrences.push(TaskOccurrence {
                source: Some((*owner, EndpointRef(child.to_owned(), checked(index)))),
                global_name,
                flat_index,
            });
            Ok(next)
        },
    )?;

    // Placement and routes keep the physical FIFO's key, even when a
    // saved floorplan is rendered without the original graph.
    let mut aliases = BTreeMap::new();
    top.assign_fifo_names(&mut aliases, top.fifo_conflicts());
    let split = top.split_conflicts(top_name, &occurrences);
    if !split.is_empty() {
        let conflicts = top.local_fifos().filter(|(_, name)| split.contains(name));
        top.assign_fifo_names(&mut aliases, conflicts);
    }
    top.rename_fifos(aliases);
    backfill_endpoints(&mut top);
    new_tasks.insert(top_name.clone(), top);

    Ok(FlatProjection {
        flat: with_tasks(graph, new_tasks),
        occurrences,
    })
}

pub(crate) fn with_tasks(graph: &TaskGraph, tasks: BTreeMap<String, Task>) -> TaskGraph {
    TaskGraph {
        schema_version: graph.schema_version,
        top: graph.top.clone(),
        target: graph.target,
        cflags: graph.cflags.clone(),
        tasks,
    }
}

/// The name a thing named `local` inside the instance `scope` takes once the
/// AI Engine partition lifts it out of that instance: `<scope>_<local>`, or
/// `local` itself in the top's scope (an empty `scope`). Such a name can
/// become a PLIO and the PL kernel's AXIS port, and `v++` names the
/// block-design net of a PL-to-AI Engine stream after that port, so it must
/// not hold `__`: Vivado rejects that in block-design names.
pub(crate) fn scoped_name(scope: &str, local: &str) -> String {
    let mut path = String::with_capacity(scope.len() + 1 + local.len());
    path.push_str(scope);
    append_scope(&mut path, local);
    path
}

pub(crate) fn append_scope(path: &mut String, local: &str) {
    if !path.is_empty() {
        path.push('_');
    }
    path.push_str(local);
}

/// Inline every invoke of `child`, qualifying each FIFO and inner call with
/// the instance name. Detach propagates. A sequential invoke at either
/// level is an error, even on calls to an empty body.
pub(crate) fn expand(
    parent: &str,
    owner: &mut Task,
    child: &str,
    def: Option<&Task>,
) -> Result<(), TransformError> {
    let refuse = |reason: String| TransformError::Inline {
        parent: parent.to_string(),
        task: child.to_string(),
        reason,
    };
    let calls = owner.tasks.remove(child).expect("selected child");
    for (index, instance) in calls.iter().enumerate() {
        if instance.step > 0 {
            return Err(refuse(format!(
                "it is invoked sequentially (step {})",
                instance.step
            )));
        }
        let Some(def) = def else { continue };
        let scope = instance.canonical_name(child, index);
        let resolve = lift_fifos(def, &mut owner.fifos, &scope, false, scoped_name)?;
        let global = |name: &str| resolve(&scope, name);
        let detached = instance.is_autorun();
        for (grandchild, group) in def.call_groups() {
            let lifted = owner.tasks.entry(grandchild.clone()).or_default();
            lifted.reserve(group.len());
            for (i, inner) in group.iter().enumerate() {
                if inner.step > 0 {
                    return Err(refuse(format!(
                        "it invokes `{grandchild}` sequentially (step {})",
                        inner.step
                    )));
                }
                let name = inner.canonical_name(grandchild, i);
                lifted.push(TaskInstance {
                    name: Some(scoped_name(&scope, &name)),
                    args: scoped_args(inner, global, &instance.args),
                    step: if detached { -1 } else { inner.step },
                    position: instance.position,
                });
            }
        }
    }
    Ok(())
}

impl Task {
    /// Internal queues by ordinal in the complete FIFO map.
    pub(crate) fn local_fifos(&self) -> impl Iterator<Item = (usize, &str)> + Clone {
        self.fifos
            .iter()
            .enumerate()
            .filter_map(|(i, (name, fifo))| fifo.depth.map(|_| (i, name.as_str())))
    }

    // Every local queue ends in the top scope. Only reserve stems that
    // can own a split bank, including a ring's unplaced element buffer
    // matched by XDC's optional FIFO suffix.
    fn split_conflicts(&self, top: &str, calls: &[TaskOccurrence]) -> HashSet<&str> {
        let mut split = HashSet::new();
        let frames = || {
            self.stream_arguments()
                .filter(|((_, _, arg), _)| arg.cat.is_frames())
        };
        if frames().next().is_none() {
            return split;
        }
        let ends = crate::frame_channel_half_instance_names(top);
        let target = |name: &str| ends.iter().any(|suffix| name.ends_with(suffix));
        let mut fixed = HashSet::new();
        for port in &self.ports {
            if port.ring.is_some() && target(&port.name) {
                fixed.insert(rtl_array_name(&port.name));
            }
        }
        for call in calls {
            if call.flat_index.is_some() {
                let cell = rtl_identifier(&call.global_name);
                if target(&cell) {
                    fixed.insert(cell);
                }
            }
        }
        let queues = self
            .local_fifos()
            .map(|(_, name)| name)
            .chain(frames().map(|(_, (name, _))| name));
        fixed.extend(queues.filter(|n| target(n)).map(rtl_array_name));
        if !fixed.is_empty() {
            for (_, (name, role)) in frames() {
                let [send, recv] = crate::frame_channel_half_instance_names(name);
                if fixed.contains(role.select(send, recv).as_str()) {
                    split.insert(name);
                }
            }
        }
        split
    }

    /// Internal queues whose default storage name belongs to an earlier
    /// lane, with their ordinals in the complete FIFO map. Keep the
    /// indexed lane, as for a numbered memory port.
    pub fn fifo_conflicts(&self) -> impl Iterator<Item = (usize, &str)> {
        Self::storage_conflicts(self.local_fifos())
    }

    /// Physical storage bases for colliding external frame banks in a
    /// placed top. Keep the FIFO keys for public pin and ring lookup.
    #[must_use]
    pub fn frame_storage_aliases(
        &self,
        streams: &BTreeMap<&str, crate::FifoBindings<'_>>,
    ) -> BTreeMap<String, String> {
        let views = streams.iter().enumerate().filter_map(|(i, (&name, fifo))| {
            (fifo.definition.depth.is_none() && fifo.frame.is_some()).then_some((i, name))
        });
        let mut aliases = BTreeMap::new();
        self.assign_fifo_names(&mut aliases, Self::storage_conflicts(views));
        aliases
    }

    fn storage_conflicts<'a>(
        names: impl Iterator<Item = (usize, &'a str)> + Clone,
    ) -> impl Iterator<Item = (usize, &'a str)> {
        // No need to index even a large array unless another base can
        // contain a collapsed subscript before its own optional '['.
        let possible = names.clone().any(|(_, name)| {
            name.as_bytes()
                .windows(2)
                .take_while(|w| w[0] != b'[')
                .any(|w| matches!(w, [b'_', b'0'..=b'9']))
        });
        let mut lanes = HashSet::new();
        // The first differing character is '[' or '_', in that order
        // in the FIFO map. Only indexed names can win a collision.
        names.filter(move |(_, name)| {
            possible
                && match rtl_array_name(name) {
                    Cow::Owned(stem) => !lanes.insert(stem),
                    Cow::Borrowed(stem) => lanes.contains(stem),
                }
        })
    }

    /// RTL names that can collide with a private `__tapa` identifier.
    /// Bound arguments include masters omitted from a partial shell.
    pub fn reserved_rtl_names(&self) -> impl Iterator<Item = Cow<'_, str>> {
        self.ports
            .iter()
            .map(|p| p.name.as_str())
            .chain(self.fifos.keys().map(String::as_str))
            .chain(self.arguments().filter_map(|(_, _, arg)| arg.name()))
            .filter(|name| name.starts_with("__tapa"))
            .map(rtl_array_name)
    }

    /// Reserve the whole storage family, including frame halves and
    /// crossing pipelines. Only conflicts need a private prefix.
    pub(crate) fn assign_fifo_names<'a>(
        &self,
        aliases: &mut BTreeMap<String, String>,
        renamed: impl Iterator<Item = (usize, &'a str)>,
    ) {
        let prefix = std::cell::LazyCell::new(|| {
            let calls = self.invocations().map(|(def, i, call)| {
                Cow::Owned(sanitize_identifier_name(&call.canonical_name(def, i)))
            });
            private_prefix("__tapa_fifo_", calls.chain(self.reserved_rtl_names()))
        });
        for (i, raw) in renamed {
            aliases.insert(
                raw.to_owned(),
                format!("{}{i}_{}", *prefix, rtl_identifier(raw)),
            );
        }
    }

    /// Rebind both ends before moving declarations. A replacement can
    /// reuse a spelling vacated by a different stream.
    pub(crate) fn rename_fifos(&mut self, aliases: BTreeMap<String, String>) {
        if aliases.is_empty() {
            return;
        }
        for call in self.tasks.values_mut().flatten() {
            for arg in call.args.values_mut() {
                if let Some(name) = arg.stream_endpoint().and_then(|(n, _)| aliases.get(n)) {
                    arg.arg = ArgSource::Name(name.clone());
                }
            }
        }
        let moved: Vec<_> = aliases
            .into_iter()
            .filter_map(|(old, new)| Some((new, self.fifos.remove(&old)?)))
            .collect();
        self.fifos.extend(moved);
    }
}

/// Use the same naming rule when lifting declarations and resolving arguments.
/// Nested external FIFOs forward a port binding. Keep each lifted end's
/// presence until backfill resolves its new index.
fn lift_fifos<'g>(
    task: &'g Task,
    destination: &mut BTreeMap<String, InterconnectDefinition>,
    scope: &str,
    top: bool,
    qualify: impl Fn(&str, &str) -> String + 'g,
) -> Result<impl Fn(&str, &str) -> Option<String> + 'g, TransformError> {
    let lifted = move |path: &str, name: &str, fifo: &InterconnectDefinition| match fifo.depth {
        Some(_) => Some(qualify(path, name)),
        None => top.then(|| name.to_owned()),
    };
    for (name, fifo) in &task.fifos {
        let Some(global) = lifted(scope, name, fifo) else {
            continue;
        };
        let entry = destination.entry(global);
        let Entry::Vacant(slot) = entry else {
            return Err(TransformError::FifoNameCollision(entry.key().clone()));
        };
        slot.insert(fifo.clone());
    }
    Ok(move |path: &str, name: &str| lifted(path, name, task.fifos.get(name)?))
}

/// Both physical flattening and selective inlining substitute one scope at
/// a time. A constant must survive any number of forwarded port bindings.
/// Upper scopes borrow the child port names. Only materialized calls own them.
fn scoped_args<'g, K: Ord + From<&'g str>>(
    instance: &'g TaskInstance,
    global: impl Fn(&str) -> Option<String>,
    bindings: &BTreeMap<impl Borrow<str> + Ord, Arg>,
) -> BTreeMap<K, Arg> {
    let mut args = BTreeMap::new();
    for (port, binding) in &instance.args {
        let arg = match (binding.name(), binding.cat.is_stream()) {
            (Some(name), true) if let Some(local) = global(name) => ArgSource::Name(local),
            (Some(name), _) if let Some(bound) = bindings.get(name) => bound.arg.clone(),
            _ => binding.arg.clone(),
        };
        args.insert(port.as_str().into(), Arg { arg, ..*binding });
    }
    args
}

/// Rebind only declared internal ends, once, in argument order.
/// An end with no surviving binding becomes external.
pub(crate) fn backfill_endpoints(owner: &mut Task) {
    let mut fifos = std::mem::take(&mut owner.fifos);
    // The declarations already arrive in name order.
    let mut slots = Vec::with_capacity(fifos.len());
    for (name, fifo) in &mut fifos {
        let producer = fifo.produced_by.take().map(|_| &mut fifo.produced_by);
        let consumer = fifo.consumed_by.take().map(|_| &mut fifo.consumed_by);
        slots.push((name.as_str(), producer, consumer));
    }
    for (((task, index, _), ..), (name, role)) in owner.stream_arguments() {
        let Ok(i) = slots.binary_search_by_key(&name, |s| s.0) else {
            continue;
        };
        let (_, p, c) = &mut slots[i];
        if let Some(slot) = role.select(p, c).take() {
            *slot = Some(EndpointRef(
                task.to_owned(),
                u32::try_from(index).expect("instance count fits u32"),
            ));
        }
    }
    owner.fifos = fifos;
}
