//! Task-graph transforms: hierarchy flattening and global naming.
//!
//! - [`flatten`] recursively lifts every leaf-task instance under the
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
use crate::interconnect::{EndpointRef, EndpointRole, InterconnectDefinition};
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
    fn source_task<'g>(&self, graph: &'g TaskGraph, occurrence: OccurrenceId) -> Option<&'g Task> {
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

struct FlatInstances {
    leaves: BTreeMap<String, Vec<TaskInstance>>,
    fifos: BTreeMap<String, InterconnectDefinition>,
    occurrences: Vec<TaskOccurrence>,
}

impl FlatInstances {
    fn push_leaf(&mut self, owner: OccurrenceId, source: EndpointRef, instance: TaskInstance) {
        let leaves = self.leaves.entry(source.0.clone()).or_default();
        let global_name = instance
            .canonical_name(&source.0, leaves.len())
            .into_owned();
        let flat_endpoint = EndpointRef(
            source.0.clone(),
            u32::try_from(leaves.len()).expect("instance count fits u32"),
        );
        self.occurrences.push(TaskOccurrence {
            parent: Some(owner),
            source: Some(source),
            global_name,
            flat_endpoint: Some(flat_endpoint),
        });
        leaves.push(instance);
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

    /// Inlining would change when a task runs: a sequential invoke orders
    /// its task against its siblings, which the parent's scope cannot keep.
    #[error("cannot inline the upper task `{task}` into `{parent}`: {reason}")]
    Inline {
        parent: String,
        task: String,
        reason: String,
    },
}

/// Build a fresh [`TaskGraph`] with all leaf-task instances re-parented
/// under the top task.
///
/// Upper-level descendants are traversed recursively; their leaf tasks and
/// FIFO connections are rewritten into the top task's scope.
pub fn flatten(graph: &TaskGraph) -> Result<TaskGraph, TransformError> {
    Ok(flatten_with_origins(graph)?.flat)
}

/// Flatten the datapath while retaining original per-occurrence ownership.
///
/// Original invocation references preserve every ancestor's argument binding
/// boundary and detach/join policy. Physical leaf endpoints are recorded in
/// the same traversal that assigns their flat indices and global names.
pub fn flatten_with_origins(graph: &TaskGraph) -> Result<FlatProjection, TransformError> {
    let top_name = &graph.top;
    let top_def = graph
        .tasks
        .get(top_name)
        .ok_or_else(|| TransformError::MissingTop(top_name.clone()))?;
    if top_def.level == TaskLevel::Lower {
        return Err(TransformError::TopIsLeaf(top_name.clone()));
    }

    // Recursively inline every upper descendant: leaf instantiations
    // float up to the top, FIFOs that live inside nested upper tasks
    // are rewritten to their global names (`<fifo>_<inst_path>_<top>`)
    // and stitched back together against the collected leaves.
    let mut collected = FlatInstances {
        leaves: BTreeMap::new(),
        fifos: BTreeMap::new(),
        occurrences: vec![TaskOccurrence {
            parent: None,
            source: None,
            global_name: top_name.clone(),
            flat_endpoint: None,
        }],
    };
    collect_leaves_recursive(
        graph,
        top_def,
        top_name,
        &BTreeMap::new(),
        OccurrenceId(0),
        &mut collected,
    )?;

    // Endpoints resolve only once every instantiation's argument
    // bindings are final.
    backfill_endpoints(&collected.leaves, &mut collected.fifos);

    let mut new_tasks = BTreeMap::new();
    for child_name in collected.leaves.keys() {
        if let Some(def) = graph.tasks.get(child_name) {
            new_tasks.insert(child_name.clone(), def.clone());
        }
    }
    let mut new_top_def = top_def.clone();
    new_top_def.tasks = collected.leaves;
    new_top_def.fifos = collected.fifos;
    new_tasks.insert(top_name.clone(), new_top_def);

    Ok(FlatProjection {
        flat: TaskGraph {
            schema_version: graph.schema_version,
            top: top_name.clone(),
            target: graph.target,
            cflags: graph.cflags.clone(),
            tasks: new_tasks,
        },
        occurrences: collected.occurrences,
    })
}

/// The name a thing named `local` inside the instance `scope` takes once the
/// AI Engine partition lifts it out of that instance: `<scope>_<local>`, or
/// `local` itself in the top's scope (an empty `scope`). Such a name can
/// become a PLIO and the PL kernel's AXIS port, and `v++` names the
/// block-design net of a PL-to-AI Engine stream after that port, so it must
/// not hold `__`: Vivado rejects that in block-design names.
pub(crate) fn scoped_name(scope: &str, local: &str) -> String {
    if scope.is_empty() {
        local.to_owned()
    } else {
        format!("{scope}_{local}")
    }
}

/// Replace every instance of each upper task in `inline` with that task's
/// children, invoked by the instance's parent under the instance's
/// bindings, until no task in the set is invoked. A FIFO the inlined
/// instance declares becomes `<instance>_<fifo>` in the parent, and an
/// inlined child is named `<instance>_<child instance>` ([`scoped_name`]).
/// A detached instance's children are detached; a sequential invoke on
/// either level is an error. Tasks no longer invoked are dropped; the top
/// always stays.
pub(crate) fn inline_uppers(
    graph: &TaskGraph,
    inline: &BTreeSet<&str>,
) -> Result<TaskGraph, TransformError> {
    let mut out = graph.clone();
    while let Some((parent, child)) = out.tasks.iter().find_map(|(parent, def)| {
        def.tasks
            .keys()
            .find(|child| {
                inline.contains(child.as_str())
                    && out
                        .tasks
                        .get(*child)
                        .is_some_and(|task| task.level == TaskLevel::Upper)
            })
            .map(|child| (parent.clone(), child.clone()))
    }) {
        inline_into(&mut out, &parent, &child)?;
    }
    let mut invoked = BTreeSet::from([out.top.clone()]);
    let mut work = vec![out.top.clone()];
    while let Some(name) = work.pop() {
        for child in out
            .tasks
            .get(&name)
            .into_iter()
            .flat_map(|t| t.tasks.keys())
        {
            if invoked.insert(child.clone()) {
                work.push(child.clone());
            }
        }
    }
    out.tasks.retain(|name, _| invoked.contains(name));
    Ok(out)
}

/// Inlines every instance of `child` that `parent` invokes.
fn inline_into(graph: &mut TaskGraph, parent: &str, child: &str) -> Result<(), TransformError> {
    let def = graph.tasks[child].clone();
    let owner = graph
        .tasks
        .get_mut(parent)
        .expect("the parent was found in this graph");
    let refuse = |reason: String| TransformError::Inline {
        parent: parent.to_string(),
        task: child.to_string(),
        reason,
    };
    for (index, instance) in owner
        .tasks
        .remove(child)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        if instance.step > 0 {
            return Err(refuse(format!(
                "it is invoked sequentially (step {})",
                instance.step
            )));
        }
        let scope = instance.canonical_name(child, index);
        let fifos = scoped_fifos(&def, false, |name| scoped_name(&scope, name));
        for (grandchild, inner) in &def.tasks {
            for (inner_index, inner_instance) in inner.iter().enumerate() {
                if inner_instance.step > 0 {
                    return Err(refuse(format!(
                        "it invokes `{grandchild}` sequentially (step {})",
                        inner_instance.step
                    )));
                }
                let name = inner_instance.canonical_name(grandchild, inner_index);
                owner
                    .tasks
                    .entry(grandchild.clone())
                    .or_default()
                    .push(TaskInstance {
                        name: Some(scoped_name(&scope, &name)),
                        args: scoped_args(inner_instance, &fifos, &instance.args),
                        step: if instance.step < 0 {
                            -1
                        } else {
                            inner_instance.step
                        },
                        position: instance.position,
                    });
            }
        }
        lift_fifos(&def, fifos, &mut owner.fifos)?;
    }
    backfill_endpoints(&owner.tasks, &mut owner.fifos);
    Ok(())
}

/// Collect leaves in preorder, resolving each invocation against its
/// owner's FIFO names and already resolved port bindings. The scope path
/// starts at the top and gains an instance prefix at each descent.
fn collect_leaves_recursive(
    graph: &TaskGraph,
    def: &Task,
    scope_path: &str,
    bindings: &BTreeMap<String, Arg>,
    owner: OccurrenceId,
    collected: &mut FlatInstances,
) -> Result<(), TransformError> {
    let is_top_scope = owner == OccurrenceId(0);
    let fifos = scoped_fifos(def, is_top_scope, |name| format!("{name}_{scope_path}"));

    for (child_def_name, instances) in &def.tasks {
        for (idx, inst) in instances.iter().enumerate() {
            let resolved_args = scoped_args(inst, &fifos, bindings);
            let child_def = graph
                .tasks
                .get(child_def_name)
                .ok_or_else(|| TransformError::MissingTop(child_def_name.clone()))?;
            let source = EndpointRef(
                child_def_name.clone(),
                u32::try_from(idx).expect("instance count fits u32"),
            );
            if child_def.level == TaskLevel::Lower {
                let instance = TaskInstance {
                    // Explicit names are local to an upper instance;
                    // promoted leaves need the ancestor path. Direct top
                    // names and globally indexed automatic names stay intact.
                    name: inst.name.as_ref().map(|name| {
                        if is_top_scope {
                            name.clone()
                        } else {
                            format!("{name}_{scope_path}")
                        }
                    }),
                    args: resolved_args,
                    step: inst.step,
                    position: inst.position,
                };
                collected.push_leaf(owner, source, instance);
            } else {
                let inst_name = inst.canonical_name(child_def_name, idx);
                let child_scope = format!("{inst_name}_{scope_path}");
                let child_occurrence = OccurrenceId(collected.occurrences.len());
                collected.occurrences.push(TaskOccurrence {
                    parent: Some(owner),
                    source: Some(source),
                    global_name: child_scope.clone(),
                    flat_endpoint: None,
                });
                collect_leaves_recursive(
                    graph,
                    child_def,
                    &child_scope,
                    &resolved_args,
                    child_occurrence,
                    collected,
                )?;
            }
        }
    }

    lift_fifos(def, fifos, &mut collected.fifos)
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
) -> BTreeMap<String, Arg> {
    let resolve = |source: &ArgSource| {
        let ArgSource::Name(name) = source else {
            return source.clone();
        };
        if let Some(global) = fifos.get(name.as_str()) {
            return ArgSource::Name(global.clone());
        }
        if let Some(bound) = bindings.get(name) {
            return bound.arg.clone();
        }
        if let Some((base, index, "")) = split_array_index(name) {
            // A literal cannot provide an array base.
            let bound = bindings
                .get(base)
                .and_then(Arg::name)
                .or_else(|| fifos.get(base).map(String::as_str));
            if let Some(bound) = bound {
                return ArgSource::Name(offset_array_binding(bound, index));
            }
        }
        source.clone()
    };
    instance
        .args
        .iter()
        .map(|(port, binding)| {
            let arg = resolve(&binding.arg);
            let cat = binding.cat;
            (port.clone(), Arg { arg, cat })
        })
        .collect()
}

fn split_array_index(name: &str) -> Option<(&str, u32, &str)> {
    let (base, rest) = name.split_once('[')?;
    let (index, suffix) = rest.split_once(']')?;
    Some((base, index.parse().ok()?, suffix))
}

fn offset_array_binding(bound: &str, offset: u32) -> String {
    if let Some((base, base_idx, suffix)) = split_array_index(bound) {
        return format!("{base}[{}]{suffix}", base_idx + offset);
    }
    format!("{bound}[{offset}]")
}

/// Index the first binding of each stream end in task, instance and
/// argument order. Only internal ends need a new instance index.
fn backfill_endpoints(
    instances: &BTreeMap<String, Vec<TaskInstance>>,
    fifos: &mut BTreeMap<String, InterconnectDefinition>,
) {
    let mut producers = BTreeMap::new();
    let mut consumers = BTreeMap::new();
    for (task, invocations) in instances {
        for (index, instance) in invocations.iter().enumerate() {
            for (name, role) in instance.args.values().filter_map(Arg::stream_endpoint) {
                let endpoints = match role {
                    EndpointRole::Consumer => &mut consumers,
                    EndpointRole::Producer => &mut producers,
                };
                endpoints.entry(name).or_insert_with(|| {
                    EndpointRef(
                        task.clone(),
                        u32::try_from(index).expect("instance count fits u32"),
                    )
                });
            }
        }
    }
    for (name, fifo) in fifos {
        if fifo.produced_by.is_some() {
            fifo.produced_by = producers.remove(name.as_str());
        }
        if fifo.consumed_by.is_some() {
            fifo.consumed_by = consumers.remove(name.as_str());
        }
    }
}
