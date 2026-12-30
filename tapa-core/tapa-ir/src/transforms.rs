//! Task-graph transforms: hierarchy flattening and global naming.
//!
//! - [`flatten`] lifts every leaf-task instance under the
//!   top task while preserving FIFO connectivity and global names.
//! - [`flatten_with_origins`] also retains original instance ownership as
//!   typed references for control lowering, without copying invocation policy.
//! - `expand` inlines one child definition at a time for the AI Engine partition.

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::{btree_map::Entry, BTreeMap, HashMap, HashSet};

use crate::graph::TaskGraph;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, EndpointRole, InterconnectDefinition};
use crate::port::{private_prefix, rtl_array_name, rtl_identifier, sanitize_identifier_name};
use crate::task::{visit_instances, Task, TaskLevel};

/// Index of one original task occurrence in [`FlatProjection::occurrences`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OccurrenceId(pub usize);

/// One original invocation and its corresponding physical identity.
///
/// The original graph owns every invocation's arguments and step. References
/// here identify that invocation within its original parent occurrence, so
/// repeated upper-task instances keep separate controller ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOccurrence {
    /// The invoking upper task, or None for a call directly from the top.
    pub owner: Option<OccurrenceId>,
    /// Task shared by the original and physical invocations.
    pub definition: Box<str>,
    /// Index under that definition in the original owner.
    pub source_index: u32,
    /// Global scope name for an upper task, or canonical flat leaf name.
    pub global_name: String,
    /// Leaf index under the same task definition in the flattened top.
    pub flat_index: Option<u32>,
}

impl TaskOccurrence {
    /// The two controllers placed at the root for a nested upper task.
    #[must_use]
    pub fn scope_controllers(&self) -> Option<[String; 2]> {
        self.flat_index.is_none().then(|| {
            [
                crate::scope_controller_instance_name(&self.global_name),
                crate::local_controller_instance_name(&self.global_name),
            ]
        })
    }
}

/// A transient flat datapath with references to the original control scopes.
///
/// Occurrence indices follow invocation preorder and exclude the top.
/// Resolve this projection against the graph it was derived from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatProjection {
    /// Leaf-task instances and globally named FIFOs for physical planning.
    pub flat: TaskGraph,
    /// Original occurrences in preorder, including upper tasks and leaves.
    pub occurrences: Vec<TaskOccurrence>,
}

impl FlatProjection {
    /// Resolve an occurrence's invocation in its original owner's scope.
    ///
    /// Arguments retain their original scope before any leaf substitutions.
    pub fn source_invocation<'g>(
        &self,
        graph: &'g TaskGraph,
        occurrence: OccurrenceId,
    ) -> Option<&'g TaskInstance> {
        let call = self.occurrences.get(occurrence.0)?;
        let owner = match call.owner {
            Some(owner) => self.occurrences.get(owner.0)?.definition.as_ref(),
            None => &graph.top,
        };
        graph
            .tasks
            .get(owner)?
            .invocation_at(&call.definition, call.source_index)
            .map(|(_, _, instance)| instance)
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
    let mut counts = expansion_counts(graph, &graph.top, |_, task| task.level == TaskLevel::Upper)?;
    counts.remove(graph.top.as_str());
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
    let mut occurrences: Vec<TaskOccurrence> = instance_list(total)?;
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
    let qualify = |path: &str, name: &str| [name, "_", path].concat();
    let ports = std::cell::LazyCell::new(|| top_def.lift_conflicts(top_name));
    let prefix = std::cell::LazyCell::new(|| top_def.fifo_prefix());
    let scoped = |path: &str, name: &str| {
        let key = qualify(path, name);
        if ports.binary_search(&key.as_str()).is_ok() {
            // Every ordinary key ends in _<top>. Extend that last component
            // to stay disjoint even from queues in unvisited descendants.
            format!("{}{key}Fifo", *prefix)
        } else {
            key
        }
    };
    let resolve = lift_fifos(top_def, &mut top.fifos, top_name, true, scoped)?;
    visit_instances(
        top_def.invocations(),
        (None::<OccurrenceId>, resolve, Vec::<(&str, Arg)>::new()),
        |(owner, resolve, bindings), (child, index, instance)| {
            let checked = |i| u32::try_from(i).expect("flat_definitions checked endpoint indices");
            let path = owner.map_or(top_name.as_str(), |id| &occurrences[id.0].global_name);
            let global = |name: &str| resolve(path, name);
            let (global_name, flat_index, next) = if let Some(leaves) = top.tasks.get_mut(child) {
                // Only explicit names nested below the top need a scope.
                let leaf = TaskInstance {
                    name: instance.explicit_name().map(|name| {
                        if owner.is_none() {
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
                let resolve = lift_fifos(def, &mut top.fifos, &path, false, scoped)?;
                let id = Some(OccurrenceId(occurrences.len()));
                (path, None, Some((def.invocations(), (id, resolve, args))))
            };
            occurrences.push(TaskOccurrence {
                owner: *owner,
                definition: child.into(),
                source_index: checked(index),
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
    let split = top.split_conflicts(&occurrences);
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

impl Task {
    /// Internal queues by ordinal in the complete FIFO map.
    pub(crate) fn local_fifos(&self) -> impl Iterator<Item = (usize, &str)> + Clone {
        self.fifos
            .iter()
            .enumerate()
            .filter_map(|(i, (name, fifo))| fifo.depth.map(|_| (i, name.as_str())))
    }

    fn frame_views(&self) -> impl Iterator<Item = (&str, EndpointRole)> {
        self.stream_arguments()
            .filter_map(|((_, _, arg), end)| arg.cat.is_frames().then_some(end))
    }

    /// Logical placement keys for local queues and bound frame banks.
    /// A view needs storage even without an external FIFO record. A key
    /// can recur when a queue and its endpoints share storage.
    pub fn storage_keys(&self) -> impl Iterator<Item = &str> {
        self.local_fifos()
            .map(|(_, name)| name)
            .chain(self.frame_views().map(|(name, _)| name))
    }

    // Only names ending in the top scope can capture a lifted queue.
    // Partial graphs can bind an external stream without declaring it.
    // Two explicit FIFO declarations still conflict in lift_fifos.
    pub(crate) fn lift_conflicts(&self, top: &str) -> Vec<&str> {
        let declared = self.ports.iter().map(|p| p.name.as_str()).filter(|name| {
            name.ends_with(top) && self.fifos.get(*name).is_none_or(|f| f.depth.is_some())
        });
        let implicit = self
            .stream_arguments()
            .map(|(_, (name, _))| name)
            .filter(|name| name.ends_with(top) && !self.fifos.contains_key(*name));
        let mut ports = declared.chain(implicit).collect::<Vec<_>>();
        ports.sort_unstable();
        ports
    }

    // A split frame bank must avoid every fixed cell, including a
    // nested task whose name overlaps a private FIFO's storage.
    fn split_conflicts(&self, calls: &[TaskOccurrence]) -> HashSet<&str> {
        if self.frame_views().next().is_none() {
            return HashSet::new();
        }
        let [send, recv] = crate::floorplan::FRAME_BANK_SUFFIXES;
        let target = |name: &str| name.ends_with(send) || name.ends_with(recv);
        let leaves = calls
            .iter()
            .filter(|call| call.flat_index.is_some())
            .map(|call| rtl_identifier(&call.global_name))
            .filter(|cell| target(cell));
        let rings = self
            .ports
            .iter()
            .filter(|p| p.ring.is_some())
            .map(|p| p.name.as_str());
        let banks = rings
            .chain(self.storage_keys())
            .filter(|n| target(n))
            .map(rtl_array_name);
        let fixed: HashSet<_> = leaves.chain(banks).collect();
        if fixed.is_empty() {
            return HashSet::new();
        }
        let mut cell = String::new();
        self.frame_views()
            .filter_map(|(name, role)| {
                crate::port::write_array_name(&mut cell, name);
                cell.push_str(role.select(send, recv));
                fixed.contains(cell.as_str()).then_some(name)
            })
            .collect()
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
            (fifo.stream_depth().is_none() && fifo.frame.is_some()).then_some((Some(i), name))
        });
        let mut aliases = BTreeMap::new();
        if views.clone().next().is_some() {
            // Local queues already own their route keys. Only move frame banks.
            let locals = self.local_fifos().map(|(_, name)| (None, name));
            let moved = Self::storage_conflicts(locals.chain(views));
            self.assign_fifo_names(&mut aliases, moved.filter_map(|(i, name)| Some((i?, name))));
        }
        aliases
    }

    // Claim names in priority order. Every collision has an indexed
    // spelling and one with a literal "_digit" before its first '['.
    // The pairs need not match. Zip covers the smaller set in full,
    // so at least one spelling of each collision is in the table.
    fn storage_conflicts<'a, T>(
        names: impl Iterator<Item = (T, &'a str)> + Clone,
    ) -> impl Iterator<Item = (T, &'a str)> {
        let indexed = names.clone().filter(|(_, name)| name.contains('['));
        let literals = names.clone().filter(|(_, name)| {
            name.as_bytes()
                .windows(2)
                .take_while(|w| w[0] != b'[')
                .any(|w| matches!(w, [b'_', b'0'..=b'9']))
        });
        let mut seen = HashMap::new();
        for ((_, lane), (_, literal)) in indexed.zip(literals) {
            seen.insert(rtl_array_name(lane), false);
            seen.insert(rtl_array_name(literal), false);
        }
        let mut cell = String::new();
        names.filter(move |(_, name)| {
            if seen.is_empty() {
                return false;
            }
            crate::port::write_array_name(&mut cell, name);
            seen.get_mut(cell.as_str())
                .is_some_and(|claimed| std::mem::replace(claimed, true))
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

    fn fifo_prefix(&self) -> String {
        let calls = self.invocations().map(|(def, i, call)| {
            Cow::Owned(sanitize_identifier_name(&call.canonical_name(def, i)))
        });
        private_prefix("__tapa_fifo_", calls.chain(self.reserved_rtl_names()))
    }

    /// Reserve the whole storage family, including frame halves and
    /// crossing pipelines. Only conflicts need a private prefix.
    pub(crate) fn assign_fifo_names<'a>(
        &self,
        aliases: &mut BTreeMap<String, String>,
        renamed: impl Iterator<Item = (usize, &'a str)>,
    ) {
        let prefix = std::cell::LazyCell::new(|| self.fifo_prefix());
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
pub(crate) fn lift_fifos<'g>(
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

/// Bindings copied from a call keep its formal names in map order.
pub(crate) fn argument<'a, T>(args: &'a [(&str, T)], name: &str) -> Option<&'a T> {
    args.binary_search_by_key(&name, |b| b.0)
        .ok()
        .map(|i| &args[i].1)
}

/// Substitute a single scope. Each upper scope keeps the original port
/// keys in map order. Only a materialized invocation needs to own them.
pub(crate) fn scoped_args<'g, K: From<&'g str>, A: Default + Extend<(K, Arg)>>(
    instance: &'g TaskInstance,
    global: impl Fn(&str) -> Option<String>,
    bindings: &[(&str, Arg)],
) -> A {
    let mut args = A::default();
    args.extend(instance.args.iter().map(|(port, binding)| {
        let arg = match (binding.name(), binding.cat.is_stream()) {
            (Some(name), true) if let Some(local) = global(name) => ArgSource::Name(local),
            (Some(name), _) if let Some(parent) = argument(bindings, name) => parent.arg.clone(),
            _ => binding.arg.clone(),
        };
        (port.as_str().into(), Arg { arg, ..*binding })
    }));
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
