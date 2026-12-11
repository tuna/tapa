//! Task definition types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::clock::ClockPeriod;
use crate::floorplan::Area;
use crate::instance::{Arg, TaskInstance};
use crate::interconnect::InterconnectDefinition;
use crate::port::{parse_array_channel_name, ArgCategory, Port};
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
    /// Instance index within the invoking task, when several exist.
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
    pub level: TaskLevel,
    /// The rewritten translation units this task compiles, as paths
    /// relative to the work dir's `rewritten/` source tree: the same
    /// list for every task, with the guard define selecting each
    /// task's variant. `tapacc` writes the tree at analyze time.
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
    /// Human-readable task name emitted by `tapacc` (e.g. the demangled
    /// template specialization). Required: `tapacc` emits it unconditionally
    /// for every task, equal to the task name for non-template tasks.
    pub readable_name: String,
    /// Per-task synthesis policy (`"hls"` / `"ignore"` / `"aie"`).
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
    #[serde(default)]
    pub tasks: BTreeMap<String, Vec<TaskInstance>>,
    /// FIFO / interconnect definitions (upper tasks only).
    #[serde(default)]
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
        deserialize_with = "deserialize_zero_area_as_none"
    )]
    pub self_area: Option<Area>,
    /// This task's area including every instantiated descendant. Post-
    /// synthesis; `None` until out-of-context synthesis measures it, and
    /// while `None` consumers derive it from `self_area` instead.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_zero_area_as_none"
    )]
    pub total_area: Option<Area>,
}

impl Task {
    /// Arguments in definition, instance and port order, with the child
    /// definition and port name as written at the invocation.
    pub(crate) fn arguments(&self) -> impl Iterator<Item = (&str, &str, &Arg)> {
        self.tasks.iter().flat_map(|(child, instances)| {
            instances
                .iter()
                .flat_map(|instance| &instance.args)
                .map(move |(port, arg)| (child.as_str(), port.as_str(), arg))
        })
    }

    /// Resolve an instance's port name to its declaration. Exact declarations
    /// win (notably the expanded ports of `mmaps`); otherwise `name[index]`
    /// resolves an in-range channel of an `istreams` / `ostreams` declaration.
    /// A missing channel count is the historical one-channel stream-array form.
    #[must_use]
    pub fn port(&self, name: &str) -> Option<&Port> {
        self.ports
            .iter()
            .find(|port| port.name == name)
            .or_else(|| {
                let (base, index) = parse_array_channel_name(name)?;
                self.ports.iter().find(|port| {
                    port.name == base
                        && matches!(port.cat, ArgCategory::Istreams | ArgCategory::Ostreams)
                        && index < port.chan_count.unwrap_or(1)
                })
            })
    }
}

/// An all-default `Area` (`"self_area": {}`) is how older fixtures spelled
/// "no data"; read it as `None` so consumers do not mistake it for a
/// measured all-zero area (which would skip child derivation and report a
/// zero total as post-synthesis truth).
fn deserialize_zero_area_as_none<'de, D>(deserializer: D) -> Result<Option<Area>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Area>::deserialize(deserializer)?.filter(|area| *area != Area::default()))
}
