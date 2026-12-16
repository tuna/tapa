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

use std::borrow::{Borrow, Cow};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};

use crate::graph::TaskGraph;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, InterconnectDefinition};
use crate::task::{PortDeclarations, Task, TaskLevel};
use crate::{ArgCategory, ParseError};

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

    /// A forwarded stream bundle cannot name a channel outside the index range.
    #[error("offset {offset} from stream binding `{binding}` exceeds a 32-bit channel index")]
    ArrayOffset { binding: String, offset: u32 },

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
    changes: Option<&'g StreamEdits>,
    expand: impl Fn(&str, &Task) -> bool,
) -> Result<ExpansionCounts<'g>, TransformError> {
    let mut order = Vec::new();
    let mut counts = graph
        .summarize_over([owner], Task::children, changes, |name, task, _| {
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

fn flat_definitions<'g>(
    graph: &'g TaskGraph,
    changes: Option<&'g StreamEdits>,
) -> Result<(usize, ExpansionCounts<'g>), TransformError> {
    let counts = expansion_counts(graph, &graph.top, changes, |_, task| {
        task.level == TaskLevel::Upper
    })?;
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
/// occurrence or channel indices, allocation failure for the instance lists, and
/// distinct FIFOs with the same flat name.
pub fn flatten_with_origins(graph: &TaskGraph) -> Result<FlatProjection, TransformError> {
    let top_name = &graph.top;
    let top_def = graph
        .tasks
        .get(top_name)
        .ok_or_else(|| TransformError::MissingTop(top_name.clone()))?;
    if top_def.level == TaskLevel::Lower {
        return Err(TransformError::TopIsLeaf(top_name.clone()));
    }

    // Resolve explicit overrides before composing slices across scopes.
    let (changes, _) = graph
        .stream_projection([top_name.as_str()], BindingPhase::Flatten)
        .map_err(|error| TransformError::Hierarchy(error.to_string()))?;
    // The same counts that check endpoint indices size the output lists.
    // Movers need definitions here, but PL projection supplies their calls.
    let (total, counts) = flat_definitions(graph, Some(&changes))?;
    let mut occurrences = instance_list(total)?;
    let mut new_tasks = BTreeMap::new();
    let mut top = top_def.clone_interface();
    for (&name, &(task, copies)) in &counts {
        if copies == 0 || task.level != TaskLevel::Lower {
            continue;
        }
        let count = usize::try_from(copies).expect("fits the checked occurrence total");
        top.tasks.insert(name.to_owned(), instance_list(count)?);
        graph.copy_task(&mut new_tasks, name, task, true);
    }
    occurrences.push(TaskOccurrence {
        parent: None,
        source: None,
        global_name: top_name.clone(),
        flat_endpoint: None,
    });
    let top_def = counts[top_name.as_str()].0;
    let qualify = |path: &str, name: &str| [name, "_", path].concat();
    let resolve = lift_fifos(top_def, &mut top.fifos, top_name, true, qualify)?;
    let mut top_ports = None;
    top_def.visit_instances(
        (OccurrenceId(0), resolve, BTreeMap::<&str, Arg>::new()),
        |(owner, resolve, bindings), (child, index, instance)| {
            let endpoint = |index| {
                EndpointRef(
                    child.to_owned(),
                    u32::try_from(index).expect("flat_definitions checked endpoint indices"),
                )
            };
            let at_top = *owner == OccurrenceId(0);
            let can_index = |base: &str, lane: &str| {
                !at_top
                    || top_def.fifos.contains_key(base)
                        && top_ports.get_or_insert_with(|| top_def.indexed_ports())(lane).is_none()
            };
            let path = &occurrences[owner.0].global_name;
            let global = |name: &str| resolve(path, name);
            let (global_name, flat_endpoint, next) = if let Some(leaves) = top.tasks.get_mut(child)
            {
                // Only explicit names nested below the top need a scope.
                let leaf = TaskInstance {
                    name: if at_top {
                        instance.name.clone()
                    } else {
                        instance.name.as_deref().map(|name| qualify(path, name))
                    },
                    args: scoped_args(instance, global, bindings, can_index)?,
                    ..*instance
                };
                let index = leaves.len();
                let name = leaf.canonical_name(child, index).into_owned();
                leaves.push(leaf);
                (name, Some(endpoint(index)), None)
            } else {
                let def = counts[child].0;
                let args = scoped_args(instance, global, bindings, can_index)?;
                let path = qualify(path, &instance.canonical_name(child, index));
                let resolve = lift_fifos(def, &mut top.fifos, &path, false, qualify)?;
                let id = OccurrenceId(occurrences.len());
                (path, None, Some((def, (id, resolve, args))))
            };
            occurrences.push(TaskOccurrence {
                parent: Some(*owner),
                source: Some(endpoint(index)),
                global_name,
                flat_endpoint,
            });
            Ok(next)
        },
    )?;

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

/// The suffix at `start..end` is being joined within `owner`. A source
/// walk entering a body that expanded separately starts a fresh suffix,
/// even when its full path already has a prefix.
#[derive(Clone, Copy)]
pub(crate) struct LiftedPath<'g> {
    owner: &'g str,
    start: usize,
    pub end: usize,
}

impl<'g> LiftedPath<'g> {
    pub fn root(owner: &'g str) -> Self {
        Self {
            owner,
            start: 0,
            end: 0,
        }
    }

    // Owners expand in name order. An earlier child is still available
    // because its direct caller is this owner or a later definition that
    // this owner lifted before the caller itself expanded.
    fn expanded(&self, child: &str) -> bool {
        child < self.owner
    }

    pub fn enter(mut self, path: &mut String, child: &'g str, name: &str, inline: bool) -> Self {
        // Joining an empty mixed name at the start of a body leaves
        // its children unprefixed, just like scoped_name("", child).
        if !inline || self.start != self.end || !name.is_empty() {
            append_scope(path, name);
        }
        self.end = path.len();
        if !inline || self.expanded(child) {
            self.owner = child;
            self.start = self.end;
        }
        self
    }
}

/// Expand each live upper task selected by `inline`, invoking its children
/// under the parent's bindings until no selected task remains. A FIFO the inlined
/// instance declares becomes `<instance>_<fifo>` in the parent, and an
/// inlined child is named `<instance>_<child instance>` ([`scoped_name`]).
/// A detached instance's children are detached; a sequential invoke on
/// either level is an error, even on calls to an empty body. The top
/// and any PL movers its AI Engine kernels require stay.
pub(crate) fn inline_uppers<T>(
    graph: &TaskGraph,
    live: &BTreeMap<&str, T>,
    inline: impl Fn(&T) -> bool,
    empty: impl Fn(&T) -> bool,
) -> Result<TaskGraph, TransformError> {
    // An earlier caller inlines the original definition. A later
    // caller sees its already expanded children. Preserve that ordering
    // without expanding owners only ever used in their original form.
    let selected = |name: &String| {
        let (&key, value) = live.get_key_value(name.as_str())?;
        inline(value).then_some(key)
    };
    let mut last_caller = BTreeMap::new();
    for &parent in live.keys() {
        for child in graph.tasks[parent].children().filter_map(selected) {
            last_caller.insert(child, parent);
        }
    }
    let mut tasks = BTreeMap::new();
    for &name in live.keys() {
        if last_caller.get(name).is_some_and(|&last| last < name) {
            continue;
        }
        let path = LiftedPath::root(name);
        let mut owner = graph.tasks[name].clone();
        owner.tasks.retain(|_, calls| !calls.is_empty());
        // Always expand the first eligible child, including newly lifted
        // children, without rescanning retained siblings.
        let mut pending = BTreeSet::from_iter(owner.children().filter_map(selected));
        if !pending.is_empty() {
            while let Some(child) = pending.pop_first() {
                let source = if path.expanded(child) {
                    &tasks
                } else {
                    &graph.tasks
                };
                let def = (!empty(&live[child])).then(|| &source[child]);
                if let Some(def) = def {
                    pending.extend(def.children().filter_map(selected));
                }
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
    tasks.retain(|name, _| selected(name).is_none());
    Ok(with_tasks(graph, tasks))
}

/// Inlines every instance of `child` that `parent` invokes.
fn expand(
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
                    args: scoped_args(inner_instance, global, &instance.args, |_, _| true)?,
                    step: if instance.step < 0 {
                        -1
                    } else {
                        inner_instance.step
                    },
                    position: instance.position,
                });
        }
    }
    Ok(())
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
    mut can_index: impl FnMut(&str, &str) -> bool,
) -> Result<BTreeMap<K, Arg>, TransformError> {
    // A whole bundle binding supplies the base channel of a slice.
    // A declared kernel lane keeps its own identity even when its
    // external FIFO is implicit and a local FIFO has the same base.
    let mut slice = |name: &str| {
        let (base, offset, "") = split_array_index(name)? else {
            return None;
        };
        let source = match bindings.get(base).and_then(Arg::name) {
            Some(bound) => Cow::Borrowed(bound),
            None if can_index(base, name) => Cow::Owned(global(base)?),
            None => return None,
        };
        Some(offset_array_binding(&source, offset))
    };
    let mut args = BTreeMap::new();
    for (port, binding) in &instance.args {
        let arg = match binding.name() {
            Some(name) if let Some(local) = global(name) => ArgSource::Name(local),
            Some(name) if let Some(bound) = bindings.get(name) => bound.arg.clone(),
            Some(name) if let Some(channel) = slice(name) => ArgSource::Name(channel?),
            _ => binding.arg.clone(),
        };
        args.insert(port.as_str().into(), Arg { arg, ..*binding });
    }
    Ok(args)
}

// Validation reports malformed source declarations in task order. Flattening
// has a distinct error for a lifted index that exceeds the channel range.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingPhase {
    Inspect,
    Flatten,
    Wire,
}

impl TaskGraph {
    pub(crate) fn has_bundle_call(&self, parent: &Task) -> bool {
        parent.tasks.iter().any(|(child, calls)| {
            self.tasks.get(child).is_some_and(|def| {
                def.level == TaskLevel::Upper
                    && def.ports.iter().any(|port| {
                        port.stream_channels().is_some()
                            && calls.iter().any(|call| call.args.contains_key(&port.name))
                    })
            })
        })
    }

    pub(crate) fn stream_projection<'g>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
        phase: BindingPhase,
    ) -> Result<(StreamEdits, StreamScopes<'g>), ParseError> {
        let mut projected = StreamProjection::new(self, phase);
        let mut changed = StreamEdits::new();
        // Avoid even a declaration index for tapacc's expanded arguments.
        let arrays = self.tasks.values().any(|task| {
            task.level == TaskLevel::Upper
                && task.ports.iter().any(|p| p.stream_channels().is_some())
        });
        if arrays && self.tasks.values().any(|task| self.has_bundle_call(task)) {
            projected.resolve(roots, |name, task| {
                changed.insert(name.to_owned(), task);
            })?;
        }
        Ok((changed, projected.scopes))
    }

    // Movers have no calls until PL projection. Flattening keeps only leaves.
    fn copy_task(&self, tasks: &mut BTreeMap<String, Task>, name: &str, task: &Task, flat: bool) {
        for (name, def) in std::iter::once((name, task)).chain(self.movers(task)) {
            if !flat || def.level == TaskLevel::Lower {
                tasks.entry(name.to_owned()).or_insert_with(|| def.clone());
            }
        }
    }

    pub(crate) fn wire_stream_bindings<'g>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
    ) -> Result<Cow<'g, Self>, ParseError> {
        let (mut tasks, mut scopes) = self.stream_projection(roots, BindingPhase::Wire)?;
        if tasks.is_empty() {
            return Ok(Cow::Borrowed(self));
        }
        if scopes.len() == self.tasks.len() {
            drop(scopes);
            for (name, task) in &self.tasks {
                tasks.entry(name.clone()).or_insert_with(|| task.clone());
            }
        } else {
            // Only the visited names are needed. Release wide lane sets
            // before copying any definitions.
            for lanes in scopes.values_mut() {
                lanes.clear();
            }
            for name in scopes.into_keys() {
                self.copy_task(&mut tasks, name, &self.tasks[name], false);
            }
        }
        Ok(Cow::Owned(with_tasks(self, tasks)))
    }
}

// Edits replace arguments only. The hierarchy, ports and call counts are unchanged.
pub(crate) type StreamEdits = BTreeMap<String, Task>;

// Keep child summaries as more roots are requested. The caller decides
// which edited bodies it needs beyond the current visit.
pub(crate) struct StreamProjection<'g> {
    source: &'g TaskGraph,
    phase: BindingPhase,
    ports: PortDeclarations<'g>,
    scopes: StreamScopes<'g>,
}

impl<'g> StreamProjection<'g> {
    pub fn new(source: &'g TaskGraph, phase: BindingPhase) -> Self {
        Self {
            source,
            phase,
            ports: PortDeclarations::default(),
            scopes: BTreeMap::new(),
        }
    }

    pub fn resolve(
        &mut self,
        roots: impl IntoIterator<Item = &'g str>,
        mut on_edit: impl FnMut(&'g str, Task),
    ) -> Result<(), ParseError> {
        let ports = &mut self.ports;
        let inspect = self.phase == BindingPhase::Inspect;
        let project = |owner, task: &'g Task, scopes: &StreamScopes| {
            // Only callers can forward lanes. Direct RTL callers without
            // graph declarations keep their original bindings.
            if task.tasks.is_empty() || (task.ports.is_empty() && task.fifos.is_empty()) {
                return Ok(BundleUses::new());
            }
            ports.add(owner, task);
            let mut edited = None;
            'binding: for arg @ (invocation, port, argument) in task.arguments() {
                let (child, index, call) = invocation;
                let Some(uses) = scopes.get(child).and_then(|scope| scope.get(port)) else {
                    continue;
                };
                let binding = ports.binding(owner, arg);
                let source = argument.name().and_then(|name| task.fifos.get(name));
                if let Err(error) = binding.validate(owner, source) {
                    if inspect {
                        continue;
                    }
                    return Err(error);
                }
                let (bound, role) = argument.stream_endpoint().expect("validated stream");
                let channel = role.select(ArgCategory::Ostream, ArgCategory::Istream);
                let array = binding
                    .parent_port
                    .is_some_and(|p| p.stream_channels().is_some());
                let direct = uses.contains_key(port);
                let mut lanes = Vec::new();
                for (lane, &offset) in uses {
                    if call.args.contains_key(lane) {
                        continue;
                    }
                    // Lane zero of a single stream or FIFO is the named wire.
                    // Only a bare array declaration needs an added subscript.
                    let target = if offset == 0 && !array {
                        Ok(bound.to_owned())
                    } else {
                        offset_array_binding(bound, offset)
                    };
                    let name = match target {
                        Ok(name) => name,
                        // Preserve the transform-time diagnostic for offset overflow.
                        Err(_) if self.phase != BindingPhase::Wire => continue 'binding,
                        Err(error) => {
                            return Err(ParseError::Schema {
                                path: format!("tasks.{owner}.tasks.{child}[{index}].args.{port}"),
                                message: error.to_string(),
                            })
                        }
                    };
                    let fifo = task.fifos.get(&name);
                    let arg = Arg::named(name, channel);
                    if !inspect {
                        // Direct lowering may start with an unchecked graph.
                        ports
                            .binding(owner, (invocation, lane, &arg))
                            .validate(owner, fifo)?;
                    }
                    lanes.push((lane.clone(), arg));
                }
                if direct && lanes.is_empty() {
                    continue;
                }
                let parent = edited.get_or_insert_with(|| task.clone());
                let args = &mut parent.tasks.get_mut(child).expect("bound child")[index].args;
                if !direct {
                    args.remove(port);
                }
                args.extend(lanes);
            }
            let uses = bundle_uses(owner, edited.as_ref().unwrap_or(task), ports);
            if let Some(edited) = edited {
                on_edit(owner, edited);
            }
            Ok(uses)
        };
        self.source
            .walk_hierarchy(roots, Task::children, inspect, &mut self.scopes, project)
    }
}

type StreamScopes<'g> = BTreeMap<&'g str, BundleUses<'g>>;
type BundleUses<'g> = BTreeMap<&'g str, BTreeMap<String, u32>>;

// Record only forwarded names. An exact binding overrides the slice at
// the call site. A bare use keeps the original argument alongside its lanes.
fn bundle_uses<'g>(owner: &str, task: &Task, ports: &PortDeclarations<'g>) -> BundleUses<'g> {
    let mut used = BundleUses::new();
    for lane in task
        .arguments()
        .filter_map(|(_, _, arg)| arg.stream_endpoint().map(|(name, _)| name))
    {
        if task
            .fifos
            .get(lane)
            .is_some_and(|fifo| fifo.depth.is_some())
        {
            continue;
        }
        let (base, index) = match split_array_index(lane) {
            Some((base, offset, "")) => (base, offset),
            _ => (lane, 0),
        };
        if let Some(port) = ports
            .exact(owner, base)
            .filter(|p| p.stream_channels().is_some())
        {
            used.entry(&port.name)
                .or_default()
                .insert(lane.to_owned(), index);
        }
    }
    used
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
