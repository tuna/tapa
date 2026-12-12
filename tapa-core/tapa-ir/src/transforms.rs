//! Task-graph transforms: hierarchy flattening and global naming.
//!
//! - [`flatten`] lifts every leaf-task instance under the
//!   top task while preserving FIFO connectivity and global names.
//! - [`flatten_with_origins`] also retains original instance ownership as
//!   typed references for control lowering, without copying invocation policy.
//! - `inline_uppers` dissolves only the upper tasks in a given set,
//!   one level at a time, keeping the rest of the hierarchy.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use crate::graph::TaskGraph;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, InterconnectDefinition};
use crate::port::AieMovers;
use crate::task::{Task, TaskLevel};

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
    /// Immediate original owner; absent only for the top occurrence.
    pub parent: Option<OccurrenceId>,
    /// Original child definition and index within the parent's task list.
    /// Absent only for the top occurrence, whose definition is `graph.top`.
    pub source: Option<EndpointRef>,
    /// Global scope name for an upper task, or canonical flat leaf name.
    pub global_name: String,
    /// Endpoint in the flattened top's task list; present only for leaves.
    pub flat_endpoint: Option<EndpointRef>,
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
        let occurrence = self.occurrences.get(occurrence.0)?;
        let name = occurrence
            .source
            .as_ref()
            .map_or(&graph.top, |source| &source.0);
        graph.tasks.get(name)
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
        let occurrence = self.occurrences.get(occurrence.0)?;
        let source = occurrence.source.as_ref()?;
        let parent = self.source_task(graph, occurrence.parent?)?;
        parent
            .tasks
            .get(&source.0)?
            .get(usize::try_from(source.1).ok()?)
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

    /// A forwarded stream bundle cannot name a channel outside the index range.
    #[error("offset {offset} from stream binding `{binding}` exceeds a 32-bit channel index")]
    ArrayOffset { binding: String, offset: u32 },

    /// The hierarchy has a cycle or its flat instance indices cannot be represented.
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

/// Count the instances lifted into one owner before materializing them.
/// In reverse postorder every caller contributes its multiplicity before
/// its callees. Only children kept in that scope need global indices.
pub(crate) fn expansion_counts<'g>(
    graph: &'g TaskGraph,
    owner: &'g str,
    expand: impl Fn(&str, &Task) -> bool,
) -> Result<BTreeMap<&'g str, (&'g Task, u64)>, TransformError> {
    let mut order = Vec::new();
    let mut counts = graph
        .summarize_over([owner], Task::children, |name, task, _| {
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
        for (child, calls) in &task.tasks {
            if calls.is_empty() {
                continue;
            }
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

// PL projection instantiates these after hierarchy transforms. Until
// then a kernel's memory port is the only reference to its movers.
pub(crate) fn mover_names(task: &Task) -> impl Iterator<Item = &String> {
    task.ports
        .iter()
        .filter_map(|port| port.aie_movers.as_ref())
        .flat_map(AieMovers::names)
}

fn flat_definitions(graph: &TaskGraph) -> Result<BTreeMap<String, Task>, TransformError> {
    let counts = expansion_counts(graph, &graph.top, |_, task| task.level == TaskLevel::Upper)?;
    let mut tasks = BTreeMap::new();
    let mut total = 0_usize;
    for (name, (task, copies)) in counts {
        if copies == 0 {
            continue;
        }
        total = total.saturating_add(usize::try_from(copies).unwrap_or(usize::MAX));
        if task.level == TaskLevel::Lower {
            tasks.insert(name.to_owned(), task.clone());
            for mover in mover_names(task) {
                if let Some(def) = graph
                    .tasks
                    .get(mover)
                    .filter(|t| t.level == TaskLevel::Lower)
                {
                    tasks.entry(mover.clone()).or_insert_with(|| def.clone());
                }
            }
        }
    }
    std::alloc::Layout::array::<TaskOccurrence>(total).map_err(|_| {
        TransformError::Hierarchy("too many task occurrences to flatten the hierarchy".into())
    })?;
    Ok(tasks)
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
/// Reject missing definitions, a leaf top, a cyclic hierarchy, unrepresentable
/// occurrence or channel indices, and distinct FIFOs with the same flat name.
pub fn flatten_with_origins(graph: &TaskGraph) -> Result<FlatProjection, TransformError> {
    let top_name = &graph.top;
    let top_def = graph
        .tasks
        .get(top_name)
        .ok_or_else(|| TransformError::MissingTop(top_name.clone()))?;
    if top_def.level == TaskLevel::Lower {
        return Err(TransformError::TopIsLeaf(top_name.clone()));
    }

    let mut new_tasks = flat_definitions(graph)?;
    let mut top = top_def.clone();
    top.tasks.clear();
    top.fifos.clear();
    let mut occurrences = vec![TaskOccurrence {
        parent: None,
        source: None,
        global_name: top_name.clone(),
        flat_endpoint: None,
    }];
    let names = scoped_fifos(top_def, true, |name| format!("{name}_{top_name}"));
    top_def.visit_instances(
        (OccurrenceId(0), names, BTreeMap::new()),
        |(owner, names, bindings), (child, index, instance)| {
            let def = &graph.tasks[child];
            let endpoint = |index| {
                EndpointRef(
                    child.to_owned(),
                    u32::try_from(index).expect("flat_definitions checked endpoint indices"),
                )
            };
            let args = scoped_args(instance, names, bindings)?;
            let path = &occurrences[owner.0].global_name;
            let qualify = |name: &str| format!("{name}_{path}");
            let (global_name, flat_endpoint, next) = match def.level {
                TaskLevel::Lower => {
                    // Only explicit names nested below the top need a scope.
                    let leaf = TaskInstance {
                        name: if *owner == OccurrenceId(0) {
                            instance.name.clone()
                        } else {
                            instance.name.as_deref().map(qualify)
                        },
                        args,
                        step: instance.step,
                        position: instance.position,
                    };
                    let leaves = top.tasks.entry(child.to_owned()).or_default();
                    let index = leaves.len();
                    let name = leaf.canonical_name(child, index).into_owned();
                    leaves.push(leaf);
                    (name, Some(endpoint(index)), None)
                }
                TaskLevel::Upper => {
                    let path = qualify(&instance.canonical_name(child, index));
                    let names = scoped_fifos(def, false, |name| format!("{name}_{path}"));
                    let id = OccurrenceId(occurrences.len());
                    (path, None, Some((def, (id, names, args))))
                }
            };
            occurrences.push(TaskOccurrence {
                parent: Some(*owner),
                source: Some(endpoint(index)),
                global_name,
                flat_endpoint,
            });
            Ok(next)
        },
        |task, (_, names, _)| lift_fifos(task, names, &mut top.fifos),
    )?;

    backfill_endpoints(&mut top);
    new_tasks.insert(top_name.clone(), top);

    Ok(FlatProjection {
        flat: with_tasks(graph, new_tasks),
        occurrences,
    })
}

fn with_tasks(graph: &TaskGraph, tasks: BTreeMap<String, Task>) -> TaskGraph {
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

/// Replace every instance of each upper task in `inline` with that task's
/// children, invoked by the instance's parent under the instance's
/// bindings, until no task in the set is invoked. A FIFO the inlined
/// instance declares becomes `<instance>_<fifo>` in the parent, and an
/// inlined child is named `<instance>_<child instance>` ([`scoped_name`]).
/// A detached instance's children are detached; a sequential invoke on
/// either level is an error. Tasks no longer reachable are dropped. The top
/// and any PL movers its AI Engine kernels require stay.
pub(crate) fn inline_uppers(
    graph: &TaskGraph,
    live: &BTreeMap<&str, &Task>,
    inline: &BTreeSet<&str>,
) -> Result<TaskGraph, TransformError> {
    // An earlier caller inlines the original definition. A later
    // caller sees its already expanded children. Preserve that ordering
    // without expanding owners only ever used in their original form.
    let selected = |name: &String| inline.get(name.as_str()).copied();
    let mut last_caller = BTreeMap::new();
    for (&parent, task) in live {
        for child in task.children().filter_map(selected) {
            last_caller.insert(child, parent);
        }
    }
    let mut tasks = BTreeMap::new();
    for (&name, &definition) in live {
        if last_caller.get(name).is_some_and(|&last| last < name) {
            continue;
        }
        let mut owner = definition.clone();
        owner.tasks.retain(|_, calls| !calls.is_empty());
        // Always expand the first eligible child, including newly lifted
        // children, without rescanning retained siblings.
        let mut pending = BTreeSet::from_iter(owner.children().filter_map(selected));
        if !pending.is_empty() {
            while let Some(child) = pending.pop_first() {
                let def = tasks.get(child).unwrap_or_else(|| &graph.tasks[child]);
                pending.extend(def.children().filter_map(selected));
                expand(name, &mut owner, child, def)?;
                // Indirect references were lifted before the last direct caller.
                if last_caller.get(child) == Some(&name) {
                    tasks.remove(child);
                }
            }
            backfill_endpoints(&mut owner);
        }
        tasks.insert(name.to_owned(), owner);
    }
    tasks.retain(|name, _| !inline.contains(name.as_str()));
    Ok(with_tasks(graph, tasks))
}

/// Inlines every instance of `child` that `parent` invokes.
fn expand(parent: &str, owner: &mut Task, child: &str, def: &Task) -> Result<(), TransformError> {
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
        let scope = instance.canonical_name(child, index);
        let fifos = scoped_fifos(def, false, |name| scoped_name(&scope, name));
        for (grandchild, inner_index, inner_instance) in def.invocations() {
            if inner_instance.step > 0 {
                return Err(refuse(format!(
                    "it invokes `{grandchild}` sequentially (step {})",
                    inner_instance.step
                )));
            }
            let name = inner_instance.canonical_name(grandchild, inner_index);
            owner
                .tasks
                .entry(grandchild.to_owned())
                .or_default()
                .push(TaskInstance {
                    name: Some(scoped_name(&scope, &name)),
                    args: scoped_args(inner_instance, &fifos, &instance.args)?,
                    step: if instance.step < 0 {
                        -1
                    } else {
                        inner_instance.step
                    },
                    position: instance.position,
                });
        }
        lift_fifos(def, fifos, &mut owner.fifos)?;
    }
    Ok(())
}

/// Nested external FIFOs resolve through their owner's port bindings.
/// At the kernel boundary the external declarations keep their names.
fn scoped_fifos(task: &Task, top: bool, rename: impl Fn(&str) -> String) -> BTreeMap<&str, String> {
    task.fifos
        .iter()
        .filter_map(|(name, fifo)| {
            let global = match fifo.depth {
                Some(_) => rename(name),
                None if top => name.clone(),
                None => return None,
            };
            Some((name.as_str(), global))
        })
        .collect()
}

/// Preserve each end's presence until backfill can resolve its new index.
fn lift_fifos(
    task: &Task,
    names: BTreeMap<&str, String>,
    destination: &mut BTreeMap<String, InterconnectDefinition>,
) -> Result<(), TransformError> {
    for (local, global) in names {
        if destination.contains_key(&global) {
            return Err(TransformError::FifoNameCollision(global));
        }
        destination.insert(global, task.fifos[local].clone());
    }
    Ok(())
}

/// Both physical flattening and selective inlining substitute one scope at
/// a time. A constant must survive any number of forwarded port bindings.
fn scoped_args(
    instance: &TaskInstance,
    fifos: &BTreeMap<&str, String>,
    bindings: &BTreeMap<String, Arg>,
) -> Result<BTreeMap<String, Arg>, TransformError> {
    let mut args = instance.args.clone();
    for binding in args.values_mut() {
        let ArgSource::Name(name) = &mut binding.arg else {
            continue;
        };
        if let Some(global) = fifos.get(name.as_str()) {
            name.clone_from(global);
        } else if let Some(bound) = bindings.get(name) {
            binding.arg.clone_from(&bound.arg);
        } else if let Some((base, offset, "")) = split_array_index(name) {
            // A whole bundle binding supplies the base channel of a slice.
            let bound = bindings
                .get(base)
                .and_then(Arg::name)
                .or_else(|| fifos.get(base).map(String::as_str));
            if let Some(bound) = bound {
                *name = offset_array_binding(bound, offset)?;
            }
        }
    }
    Ok(args)
}

fn split_array_index(name: &str) -> Option<(&str, u32, &str)> {
    let (base, index, suffix) = crate::port::array_parts(name)?;
    Some((base, index.parse().ok()?, suffix))
}

fn offset_array_binding(bound: &str, offset: u32) -> Result<String, TransformError> {
    let Some((base, index, suffix)) = split_array_index(bound) else {
        return Ok(format!("{bound}[{offset}]"));
    };
    let channel = index
        .checked_add(offset)
        .ok_or_else(|| TransformError::ArrayOffset {
            binding: bound.to_owned(),
            offset,
        })?;
    Ok(format!("{base}[{channel}]{suffix}"))
}

/// Rebind only declared internal ends, once, in argument order.
/// An end with no surviving binding becomes external.
fn backfill_endpoints(owner: &mut Task) {
    let mut fifos = std::mem::take(&mut owner.fifos);
    let mut slots = BTreeMap::new();
    for (name, fifo) in &mut fifos {
        let producer = fifo.produced_by.take().map(|_| &mut fifo.produced_by);
        let consumer = fifo.consumed_by.take().map(|_| &mut fifo.consumed_by);
        slots.insert(name.as_str(), (producer, consumer));
    }
    for ((task, index, _), _, arg) in owner.arguments() {
        let Some((name, role)) = arg.stream_endpoint() else {
            continue;
        };
        if let Some(slot) = slots
            .get_mut(name)
            .and_then(|(p, c)| role.select(p, c).take())
        {
            *slot = Some(EndpointRef(
                task.to_owned(),
                u32::try_from(index).expect("instance count fits u32"),
            ));
        }
    }
    owner.fifos = fifos;
}
