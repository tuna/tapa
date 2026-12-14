//! Root task-graph container.
//!
//! `TaskGraph` is the single root type for both the `tapacc` output and the
//! post-synthesis design model; it is persisted inside the work dir's
//! `tapa.json`, which `tapa pack` copies verbatim into the `.zip` archive for
//! `frt-cosim` to read back.
//! Field declaration order is stable so serializing re-emits keys
//! deterministically; `tasks` uses [`BTreeMap`] so keys come out
//! alphabetically, matching the sorted order `tapa analyze` writes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::ParseError;
use crate::instance::ArgSource;
use crate::port::{ArgCategory, Port};
use crate::target::Target;
use crate::task::{PortDeclarations, Task, TaskLevel};
use crate::{InterconnectDefinition, PortBinding};

/// The PL storage of a stream with an end that moves frames by view: one
/// memory of `banks` frames, handed between the ends in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameChannel {
    /// Elements in a frame.
    pub frame: u32,
    /// Frames the channel holds: as many as the stream's depth, and at
    /// least two, so one end fills a frame while the other drains one.
    pub banks: u32,
    /// The producer writes frames in place.
    pub producer_view: bool,
    /// The consumer reads frames in place.
    pub consumer_view: bool,
}

impl FrameChannel {
    /// Depth of the element stream that copies frames between the two
    /// halves of a channel whose ends the floorplan puts in different
    /// slots; the halves hold the frames.
    pub const COPY_DEPTH: u32 = 2;
}

/// A stream argument of a Vitis top carried by a ring of frame slots in
/// device memory, in place of an AXIS port.
///
/// The host fills (input) or empties (output) slots, and a mover in the
/// top moves each frame between its slot and the argument's frame channel.
/// Two frame counters in the control registers, after the last argument,
/// hand the slots over: frames the host has written (input) or taken
/// (output), and frames the kernel has taken (input) or written (output).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ring {
    /// The top's stream port.
    pub port: String,
    /// The kernel reads the frames.
    pub input: bool,
    /// Elements in a frame.
    pub frame: u32,
    /// Frames the ring holds.
    pub slots: u32,
}

impl Ring {
    // Frame counters wrap modulo 2^32. The shape register dedicates
    // bit 63 to direction, leaving only 31 bits for the slot count.
    fn valid_slots(slots: u32) -> bool {
        slots.is_power_of_two() && slots < 1 << 31
    }

    /// Storage shared by the RTL mover and its host mapping.
    ///
    /// # Errors
    /// Rejects an unencodable shape, an unsupported physical element
    /// width in bits or a mapping too large to address as a byte slice.
    pub fn byte_len(&self, width: u32) -> Result<usize, String> {
        if !(8..=512).contains(&width) || !width.is_power_of_two() {
            return Err(format!(
                "a ring in device memory moves elements of 8 to 512 bits, a \
                 power of two, and this argument's are {width} bits"
            ));
        }
        if self.frame == 0 || !Self::valid_slots(self.slots) {
            return Err(format!(
                "invalid ring shape of {} frames of {} elements",
                self.slots, self.frame
            ));
        }
        (self.frame as usize)
            .checked_mul(self.slots as usize)
            .and_then(|count| count.checked_mul((width / 8) as usize))
            .filter(|&bytes| isize::try_from(bytes).is_ok())
            .ok_or_else(|| format!("the ring of `{}` exceeds the host address range", self.port))
    }
}

/// A control register of a ring, after the top's last argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingRegister {
    pub name: String,
    pub bits: u32,
    /// The host writes it; the kernel writes the others.
    pub host_writes: bool,
}

/// The registers of the ring of the top's port `port`.
///
/// In order: frames the host has moved, frames the kernel has moved, and
/// the ring's shape (the frame's elements in the low word, the slots in the
/// high word, whose top bit is set when the kernel reads the frames).
#[must_use]
pub fn ring_registers(port: &str) -> [RingRegister; 3] {
    let port = crate::port::sanitize_array_name(port);
    let register = |suffix: &str, bits, host_writes| RingRegister {
        name: format!("{port}_{suffix}"),
        bits,
        host_writes,
    };
    [
        register("host_frames", 32, true),
        register("kernel_frames", 32, false),
        register("ring_shape", 64, false),
    ]
}

/// The PLIO between the ring of a PL-less top's stream argument `port` and
/// the AI Engine graph (see [`crate::RingPlio`]): the name of the graph's
/// PLIO and of the PL kernel's AXIS port.
#[must_use]
pub fn ring_plio(port: &str) -> String {
    format!("{}_plio", crate::port::sanitize_array_name(port))
}

/// The PLIO carrying the frame count of the output ring of `port` (see
/// [`crate::RingPlio::Count`]).
#[must_use]
pub fn ring_count_plio(port: &str) -> String {
    format!("{}_count", crate::port::sanitize_array_name(port))
}

/// The Verilog modules TAPA ships beside the RTL of every design.
///
/// They are `tapa-codegen`'s support assets. A task's RTL module takes the
/// task's name, so a task may take none of these names, nor that of a
/// generated `axi_crossbar_{S}x{M}` crossbar.
pub const SUPPORT_MODULES: &[&str] = &[
    "arbiter",
    "async_mmap",
    "axi_crossbar",
    "axi_crossbar_addr",
    "axi_crossbar_rd",
    "axi_crossbar_wr",
    "axi_register_rd",
    "axi_register_wr",
    "axis_to_stream_adapter",
    "burst_split",
    "detect_burst",
    "fifo",
    "fifo_almost_full",
    "fifo_bram",
    "fifo_bram_almost_full",
    "fifo_fwd",
    "fifo_reg",
    "fifo_srl",
    "fifo_srl_almost_full",
    "fifo_srl_almost_full_internal",
    "frame_channel",
    "frame_ring",
    "generate_last",
    "priority_encoder",
    "relay_station",
    "ring_count",
    "stream_to_axis_adapter",
    "tapa_control_pipeline",
    "tapa_control_pipeline_stage",
    "tapa_global_controller",
    "tapa_hs_pipeline",
    "tapa_hs_pipeline_body",
    "tapa_hs_pipeline_head",
    "tapa_hs_pipeline_head_gate",
    "tapa_local_controller",
];

/// Whether `name` is a module TAPA ships with a design (see
/// [`SUPPORT_MODULES`]).
fn is_support_module(name: &str) -> bool {
    let crossbar = name.strip_prefix("axi_crossbar_").and_then(|shape| {
        let (slaves, masters) = shape.split_once('x')?;
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        Some(digits(slaves) && digits(masters))
    });
    SUPPORT_MODULES.contains(&name) || crossbar == Some(true)
}

/// Root of the unified task graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskGraph {
    /// Producer schema version, stamped by `tapacc`. Absent means a
    /// pre-versioning (v1) producer, whose invoke-site constants this
    /// schema would misread as wire names, so both directions of mismatch
    /// are rejected with a clear regenerate message instead of a
    /// field-level misparse.
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Name of the top-level task.
    pub top: String,
    /// Compilation flow target, e.g. [`Target::XilinxVitis`]. Serializes as
    /// the wire string `"xilinx-vitis"` / `"xilinx-hls"`.
    pub target: Target,
    /// C++ compiler flags.
    #[serde(default)]
    pub cflags: Vec<String>,
    /// Task definitions keyed by task name.
    #[serde(deserialize_with = "crate::error::named_map")]
    pub tasks: BTreeMap<String, Task>,
}

/// The task-graph schema version this crate reads and writes.
pub const SCHEMA_VERSION: u32 = 4;

/// A pre-versioning producer's graph is version 1 by definition.
const fn default_schema_version() -> u32 {
    1
}

/// Largest frame in elements per task and forwarded port. A task's entry
/// appears once all of its children have been resolved.
type PortFrames<'g> = BTreeMap<&'g str, BTreeMap<&'g str, u32>>;

impl TaskGraph {
    /// Parse one JSON task-graph document with field-path error diagnostics.
    pub fn from_json(json: &str) -> Result<Self, ParseError> {
        let graph: Self = crate::error::parse_json(json)?;
        graph.validate()?;
        Ok(graph)
    }

    /// Validate graph invariants at both frontend and persisted-state boundaries.
    ///
    /// # Errors
    ///
    /// A schema version other than [`SCHEMA_VERSION`], a missing top task, a
    /// task named after a [support module](SUPPORT_MODULES), duplicate port
    /// names within a task, a leaf invoking a child, an undeclared child,
    /// a cycle in the task hierarchy, an invalid invoke-site constant, an
    /// argument bound to a port its child lacks or to an incompatible parent port/FIFO,
    /// a stream with duplicate readers or writers, contradictory endpoint
    /// references or mismatched element widths, a runtime scalar forwarded
    /// at a different width, an AI Engine stream that does not carry whole
    /// 32-bit words, an invalid PLIO setting, a kernel argument ID that exceeds
    /// 32 bits, a zero-width port, a stream of depth 0, a misplaced ring or one whose
    /// slot count is not a nonzero power of two, an `async_mmap`
    /// element that is not a power of two of at least 8 bits, a frame
    /// size missing from a view or specified on an incompatible port,
    /// or a stream shallower than a frame it carries.
    pub fn validate(&self) -> Result<(), ParseError> {
        if self.schema_version > SCHEMA_VERSION {
            return Err(ParseError::UnsupportedSchemaVersion {
                found: self.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        if self.schema_version < SCHEMA_VERSION {
            return Err(ParseError::OutdatedSchemaVersion {
                found: self.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        let Some(top) = self.tasks.get(&self.top) else {
            return Err(ParseError::Schema {
                path: "top".to_string(),
                message: format!("top task `{}` is not declared in `tasks`", self.top),
            });
        };
        let ports = self.validate_declarations()?;
        self.try_summarize_hierarchy(
            self.tasks.keys().map(String::as_str),
            |name, task, frames| task.validate_bindings(name, &ports, frames),
        )?;
        crate::port::checked_kernel_arg_count(&top.ports, self.target).map_err(|message| {
            ParseError::Schema {
                path: format!("tasks.{}.ports", self.top),
                message,
            }
        })?;
        Ok(())
    }

    /// Check the schema in declaration order and index the ports once for
    /// the child-first binding checks.
    fn validate_declarations(&self) -> Result<PortDeclarations<'_>, ParseError> {
        let mut ports = PortDeclarations::default();
        let mut ring_frame = self.frame_lookup(true);
        for (name, task) in &self.tasks {
            if is_support_module(name) {
                return Err(ParseError::Schema {
                    path: format!("tasks.{name}"),
                    message: format!(
                        "task `{name}` has the name of the Verilog module `{name}` that TAPA \
                         ships with the generated RTL; rename the task"
                    ),
                });
            }
            let issue = |index: usize, field: &str, message| ParseError::Schema {
                path: format!("tasks.{name}.ports[{index}].{field}"),
                message,
            };
            if let Some((index, port)) = ports.add(name, task) {
                return Err(issue(
                    index,
                    "name",
                    format!("task `{name}` declares port `{}` twice", port.name),
                ));
            }
            for (index, port) in task.ports.iter().enumerate() {
                if let Some(message) = port.width_problem(name, task) {
                    return Err(issue(index, "width", message));
                }
                if let Err(error) = port.requested_plio(name, &port.name) {
                    return Err(issue(index, "aie_plio", error.0));
                }
                // The channel's bank count divides by its frame size.
                if port.frame == Some(0) {
                    let message = format!(
                        "port `{}` of task `{name}` moves frames of 0 elements; a frame \
                         holds at least one",
                        port.name
                    );
                    return Err(issue(index, "frame", message));
                }
                if let Some(message) = self.ring_problem(name, task, port, &mut ring_frame) {
                    return Err(issue(index, "ring", message));
                }
                if name == &self.top && port.cat.is_frames() {
                    return Err(ParseError::FrameChannel {
                        task: name.clone(),
                        stream: port.name.clone(),
                        problem: "a top task's frame port has no task to hold its frame \
                                  channel; invoke the leaf from an upper top task"
                            .to_string(),
                    });
                }
                // Only the PL projection annotates a ring's upper port.
                // In the input graph the frame size belongs to the leaf.
                let accepts_frame = task.level == TaskLevel::Lower
                    && (port.cat.is_frames() || port.cat.is_single_stream());
                let problem = match port.frame {
                    None if port.cat.is_frames() => "has no frame size",
                    Some(_) if !accepts_frame => {
                        "has a frame size, but only a leaf's frame port or single stream can declare one"
                    }
                    _ => continue,
                };
                let message = format!("port `{}` of task `{name}` {problem}", port.name);
                return Err(issue(index, "frame", message));
            }
            // A writer to a zero-depth FIFO could never write.
            for (stream, fifo) in &task.fifos {
                if fifo.depth == Some(0) {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{name}.fifos.{stream}.depth"),
                        message: format!(
                            "stream `{stream}` of task `{name}` has depth 0; a \
                             stream holds at least one element"
                        ),
                    });
                }
            }
        }
        Ok(ports)
    }

    /// A ring belongs to a Vitis top stream reaching a frame port, including
    /// each lane of an AI Engine top. Its slot count is a nonzero power
    /// of two: both sides count frames modulo 2^32, but the host selects
    /// `count % slots` while the RTL advances through slots in order, so only
    /// a power of two keeps them in step when the counter wraps.
    fn ring_problem(
        &self,
        name: &str,
        task: &Task,
        port: &Port,
        frame: &mut impl FnMut(&str, &str, Option<&Port>) -> Option<u32>,
    ) -> Option<String> {
        let slots = port.ring?;
        if self.target != Target::XilinxVitis {
            return Some(format!(
                "ring port `{}` of task `{name}` appears in target `{}`; rings \
                 exist only in `xilinx-vitis` graphs",
                port.name,
                self.target.as_str()
            ));
        }
        let is_top_frame_stream = name == self.top
            && task.level == TaskLevel::Upper
            && (port.cat.is_single_stream()
                || (task.synth == crate::SynthTarget::Aie
                    && port.stream_channels().is_some_and(|n| n > 0)))
            && port
                .stream_names()
                .all(|lane| frame(name, &lane, Some(port)).is_some());
        if !is_top_frame_stream {
            return Some(format!(
                "ring annotation on port `{}` of task `{name}`; only a stream \
                 port of the upper top task `{}` that reaches a frame port has a ring",
                port.name, self.top
            ));
        }
        (!Ring::valid_slots(slots)).then(|| {
            format!(
                "ring port `{}` of task `{name}` has {slots} slots; a ring holds \
                 a power-of-two number of frames that fits in 31 bits",
                port.name
            )
        })
    }

    /// The frame size of the port `port` of `task` when the port moves
    /// frames by view: a leaf's `iframes` / `oframes`, or an upper task's
    /// stream port bound to one below it, which then carries the view's
    /// signals through the upper task. A stream array forwards each
    /// channel independently under its indexed name.
    #[must_use]
    pub fn view_frame(&self, task: &str, port: &str) -> Option<u32> {
        self.frame_lookup(false)(task, port, Some(self.tasks.get(task)?.port(port)?))
    }

    /// Build a lookup for repeated [`Self::view_frame`] queries. Index only
    /// visited declarations and reuse the result along each forwarding chain.
    pub fn indexed_view_frames(&self) -> impl FnMut(&str, &str) -> Option<u32> + '_ {
        let mut frame = self.frame_lookup(false);
        move |task, port| frame(task, port, None)
    }

    /// A ring also moves whole frames through a leaf's
    /// `[[tapa::frame(N)]]` stream port. PL views require a frame port.
    pub(crate) fn frame_lookup(
        &self,
        leaf_streams: bool,
    ) -> impl FnMut(&str, &str, Option<&Port>) -> Option<u32> + '_ {
        use FrameLink::{Forward, Value};
        let mut declarations = BTreeMap::new();
        let mut forwarded = BTreeMap::new();
        let mut pending = Vec::new();
        let mut path = Vec::new();
        move |task, port, mut declaration| {
            let mut next = Some(Forward(task, port));
            pending.clear();
            let mut linear = true;
            let frame = loop {
                let (task, port) = match next.take().or_else(|| pending.pop()) {
                    Some(Forward(task, port)) => (task, port),
                    Some(Value(None)) => continue,
                    Some(Value(frame)) => break frame,
                    None => break None,
                };
                let Some((key, def)) = self.tasks.get_key_value(task) else {
                    continue;
                };
                let Some(own) = declaration.take().or_else(|| {
                    declarations
                        .entry(key)
                        .or_insert_with(|| def.indexed_ports())(port)
                }) else {
                    continue;
                };
                let leaf = def.level == TaskLevel::Lower;
                if own.cat.is_frames() || (leaf_streams && leaf) {
                    if own.frame.is_some() {
                        break own.frame;
                    }
                } else if !leaf && own.cat.is_stream() {
                    let links = forwarded
                        .entry(key)
                        .or_insert_with(|| def.forwarded_ports());
                    let start = links.partition_point(|&(source, _)| source < port);
                    let end = links.partition_point(|&(source, _)| source <= port);
                    let Some(((_, first), others)) = links[start..end].split_first_mut() else {
                        continue;
                    };
                    next = Some(*first);
                    if matches!(first, Forward(..)) {
                        // Revisiting an active port must skip this path.
                        path.push((key, start, *first));
                        *first = Value(None);
                        linear &= others.is_empty();
                        pending.extend(others.iter().rev().map(|&(_, target)| target));
                    }
                }
            };
            // A single chain shares one result. Before validation a branch
            // can loop back to an earlier node, so its first reachable frame
            // depends on the starting point. Forget those visits.
            while let Some((key, index, original)) = path.pop() {
                let link = &mut forwarded.get_mut(key).expect("indexed task")[index];
                link.1 = if linear { Value(frame) } else { original };
            }
            frame
        }
    }

    /// The top's stream arguments a device-memory ring carries (see
    /// [`Ring`]), in port order.
    #[must_use]
    pub fn rings(&self) -> Vec<Ring> {
        let Some(top) = self.tasks.get(&self.top) else {
            return Vec::new();
        };
        let mut frame = self.frame_lookup(true);
        top.ports
            .iter()
            .filter(|port| port.ring.is_some())
            .flat_map(|port| port.stream_names().map(move |lane| (port, lane)))
            .filter_map(|(port, lane)| {
                Some(Ring {
                    input: port.cat.is_input_stream(),
                    // A PL-less top's argument reaches the AI Engine graph,
                    // whose PL projection records the frame.
                    frame: frame(&self.top, &lane, Some(port)).or(port.frame)?,
                    port: lane.into_owned(),
                    slots: port.ring?,
                })
            })
            .collect()
    }

    /// PL projection instantiates these definitions later. Until then a
    /// kernel's memory port is the only reference to its movers.
    pub(crate) fn movers<'g>(
        &'g self,
        task: &'g Task,
    ) -> impl Iterator<Item = (&'g str, &'g Task)> {
        task.ports
            .iter()
            .filter_map(|port| port.aie_movers.as_ref())
            .flat_map(crate::AieMovers::names)
            .filter_map(|name| Some((name.as_str(), self.tasks.get(name)?)))
    }

    /// Summarize each definition reachable from `roots` once, after its
    /// children. The callback receives the definition name, task and all
    /// completed summaries. Missing definitions are left to invocation
    /// validation. An explicit stack keeps deep hierarchies off the call stack.
    ///
    /// # Errors
    /// Returns the callback's first error or reports a hierarchy cycle or
    /// a leaf task that invokes a child.
    pub fn try_summarize_hierarchy<'g, T, E: From<ParseError>>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
        summarize: impl FnMut(&'g str, &'g Task, &BTreeMap<&'g str, T>) -> Result<T, E>,
    ) -> Result<BTreeMap<&'g str, T>, E> {
        self.summarize_over(roots, |task| task.tasks.keys(), summarize)
    }

    /// Validation follows every declared group. Physical passes only
    /// follow children with instances, including zero-argument calls.
    pub(crate) fn summarize_over<'g, T, E: From<ParseError>, I: Iterator<Item = &'g String>>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
        edges: impl Fn(&'g Task) -> I,
        mut summarize: impl FnMut(&'g str, &'g Task, &BTreeMap<&'g str, T>) -> Result<T, E>,
    ) -> Result<BTreeMap<&'g str, T>, E> {
        // Flattening and AI Engine expansion stop at leaves. Check this
        // even when a transform receives a graph built directly in memory.
        let enter = |name: &'g str, task: &'g Task| {
            if task.level == TaskLevel::Lower {
                if let Some(child) = task.children().next() {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{name}.tasks.{child}[0]"),
                        message: format!("leaf task `{name}` cannot invoke task `{child}`"),
                    });
                }
            }
            Ok((name, task, edges(task)))
        };
        let mut complete = BTreeMap::new();
        let mut path = Vec::new();
        let mut active = BTreeMap::new();
        for root in roots {
            if complete.contains_key(root) {
                continue;
            }
            let Some(task) = self.tasks.get(root) else {
                continue;
            };
            path.push(enter(root, task)?);
            active.insert(root, 0);
            while let Some((parent, task, children)) = path.last_mut() {
                let parent = *parent;
                let Some(child) = children.next().map(String::as_str) else {
                    complete.insert(parent, summarize(parent, task, &complete)?);
                    active.remove(parent);
                    path.pop();
                    continue;
                };
                if complete.contains_key(child) {
                    continue;
                }
                // Invocation validation diagnoses missing definitions. The AI
                // Engine projection can also query a graph before validation.
                let Some(task) = self.tasks.get(child) else {
                    continue;
                };
                if let Some(start) = active.insert(child, path.len()) {
                    let mut cycle: Vec<_> = path[start..].iter().map(|(name, ..)| *name).collect();
                    cycle.push(child);
                    return Err(ParseError::Schema {
                        path: format!("tasks.{parent}.tasks.{child}"),
                        message: format!("task hierarchy contains a cycle: {}", cycle.join(" -> ")),
                    }
                    .into());
                }
                path.push(enter(child, task)?);
            }
        }
        Ok(complete)
    }
}

impl Port {
    /// AI Engine streams move whole words. An `async_mmap` bridge moves
    /// one element per AXI beat, a power of two of bytes.
    fn width_problem(&self, name: &str, task: &Task) -> Option<String> {
        let width = self.width;
        // RTL declarations use width - 1 as their most-significant index.
        if width == 0 {
            return Some(format!(
                "port `{}` of task `{name}` has width 0; a port carries at least one bit",
                self.name
            ));
        }
        if task.synth == crate::SynthTarget::Aie && self.cat.is_stream() {
            return self.aie_stream_words(name).err().map(|error| error.0);
        }
        if self.cat != ArgCategory::AsyncMmap || (width >= 8 && width.is_power_of_two()) {
            return None;
        }
        let guidance = width.max(8).checked_next_power_of_two().map_or_else(
            || "use a power-of-two width representable in 32 bits".to_string(),
            |padded| format!("pad the element type to {padded} bits"),
        );
        Some(format!(
            "async_mmap port `{}` of task `{name}` has {width}-bit elements; \
             an async_mmap element is a power of two of at least 8 bits; {guidance}",
            self.name
        ))
    }
}

impl<'g> PortBinding<'g> {
    /// Validate the same declarations used for planning and wiring. A
    /// constant always names a scalar declaration exactly.
    fn validate(
        self,
        owner: &str,
        fifo: Option<&InterconnectDefinition>,
    ) -> Result<&'g Port, ParseError> {
        let (child, name, arg) = (self.invocation.0, self.port_name, self.argument);
        let schema = |message| ParseError::Schema {
            path: format!("tasks.{owner}.tasks.{child}.args.{name}"),
            message,
        };
        let bound = match &arg.arg {
            ArgSource::Name(bound) => bound.as_str(),
            ArgSource::Literal(value) => {
                let message = match self.port.filter(|p| p.name == name) {
                    _ if !value.is_valid() => format!(
                        "invalid constant {value}: the value must fit a width of 1..=64 bits"
                    ),
                    _ if !arg.cat.is_scalar() => format!(
                        "constant {value} bound to a `{}` port; only scalar ports take constants",
                        arg.cat.as_str()
                    ),
                    None => {
                        format!("constant {value} has no declared child port `{child}.{name}`")
                    }
                    Some(port) if !port.cat.is_scalar() => format!(
                        "constant {value} bound to a declared `{}` port; only scalar \
                         ports take constants",
                        port.cat.as_str()
                    ),
                    Some(port) if value.width != port.width => format!(
                        "constant {value} is {} bits wide, but the scalar port \
                         `{child}.{name}` is {} bits wide",
                        value.width, port.width
                    ),
                    Some(port) => return Ok(port),
                };
                return Err(schema(message));
            }
        };
        let error =
            |problem: String| schema(format!("`{bound}` is bound to `{name}`, but {problem}"));
        let Some(port) = self.port else {
            return Err(error(format!("`{child}` declares no port `{name}`")));
        };
        let problem = match self.parent_port {
            _ if !arg.cat.matches_child_port(port.cat) => format!(
                "a `{}` argument cannot bind the `{}` port `{child}.{}`",
                arg.cat.as_str(),
                port.cat.as_str(),
                port.name
            ),
            Some(parent) if !arg.cat.matches_parent_port(parent.cat) => format!(
                "a `{}` argument cannot bind the `{}` parent port `{owner}.{bound}`",
                arg.cat.as_str(),
                parent.cat.as_str()
            ),
            // A named scalar forwards its bits. Only literals are converted
            // to the child's width by the frontend.
            Some(parent) if port.cat.is_scalar() && port.width != parent.width => format!(
                "the scalar port `{child}.{name}` is {} bits wide, \
                 but the parent scalar port `{owner}.{bound}` is {} bits wide",
                port.width, parent.width
            ),
            Some(parent) if port.cat.is_stream() && port.width != parent.width => format!(
                "the stream port `{child}.{name}` has {}-bit elements, \
                 but the parent stream port `{owner}.{bound}` has {}-bit elements",
                port.width, parent.width
            ),
            Some(parent)
                if port.cat == ArgCategory::Mmap
                    && port.chan_count.is_some()
                    && (parent.width, parent.chan_count, parent.chan_size)
                        != (port.width, port.chan_count, port.chan_size) =>
            {
                format!(
                    "the hmap port `{child}.{}` takes an hmap of its own \
                     shape, which `{owner}.{bound}` is not",
                    port.name
                )
            }
            None if fifo.is_none() => {
                format!("`{owner}` declares no port or FIFO `{bound}`")
            }
            None if !arg.cat.is_stream() => format!(
                "a `{}` argument cannot bind the FIFO `{owner}.{bound}`",
                arg.cat.as_str()
            ),
            None if arg.cat.is_frames() && fifo.is_some_and(|f| f.depth.is_none()) => {
                return Err(ParseError::FrameChannel {
                    task: owner.to_owned(),
                    stream: bound.to_owned(),
                    problem: format!(
                        "frame port `{name}` must bind a stream the task declares or one of \
                         its stream ports"
                    ),
                });
            }
            Some(_) | None => return Ok(port),
        };
        Err(error(problem))
    }
}

#[derive(Clone, Copy)]
enum FrameLink<'g> {
    Forward(&'g str, &'g str),
    Value(Option<u32>),
}

impl Task {
    /// A stream has one reader or writer. Before binding validation,
    /// ring queries can encounter duplicates. Keep the first port per
    /// child in definition order to preserve their diagnostics.
    fn forwarded_ports(&self) -> Vec<(&str, FrameLink<'_>)> {
        let mut links: Vec<_> = self
            .arguments()
            .filter_map(|((child, ..), port, arg)| Some((arg.name()?, child, port)))
            .collect();
        links.sort_by_key(|&(name, ..)| name);
        links.dedup_by_key(|&mut (name, child, _)| (name, child));
        links
            .into_iter()
            .map(|(name, child, port)| (name, FrameLink::Forward(child, port)))
            .collect()
    }

    /// Validate every argument once, after its child's frame sizes are
    /// known. Forward the largest frame through each port and check both
    /// ends of each local stream against the actual invocation bindings.
    fn validate_bindings<'g>(
        &'g self,
        task: &'g str,
        ports: &PortDeclarations<'g>,
        children: &PortFrames<'g>,
    ) -> Result<BTreeMap<&'g str, u32>, ParseError> {
        let mut frames: BTreeMap<_, _> = self
            .ports
            .iter()
            .filter_map(|port| Some((port.name.as_str(), port.frame?)))
            .collect();
        let child_frames = |child: &str| {
            children.get(child).ok_or_else(|| ParseError::Schema {
                path: format!("tasks.{task}.tasks.{child}"),
                message: format!("task `{task}` invokes undeclared task `{child}`"),
            })
        };
        let mut streams = BTreeMap::new();
        for binding in ports.bindings(task, self) {
            let (child, index, _) = binding.invocation;
            let name = binding.port_name;
            let source = binding.argument.name();
            let frame = match source {
                Some(_) => child_frames(child)?.get(name).copied(),
                None => None,
            };
            let fifo = source.and_then(|s| self.fifos.get(s));
            let port = binding.validate(task, fifo)?;
            let Some(stream) = source else {
                continue;
            };
            let depth = fifo.and_then(|f| f.depth);
            if let Some(frame) = frame {
                if binding.parent_port.is_some() {
                    let entry = frames.entry(stream).or_default();
                    *entry = (*entry).max(frame);
                }
                if let Some(depth) = depth.filter(|&n| n < frame) {
                    return Err(ParseError::FrameDepth {
                        task: task.to_owned(),
                        stream: stream.to_owned(),
                        depth,
                        port: format!("{child}.{name}"),
                        frame,
                    });
                }
            }
            let end = binding.argument.stream_endpoint();
            if depth.is_none() && end.is_none() {
                continue;
            }
            let (width, producer, consumer) =
                streams.entry(stream).or_insert((port.width, None, None));
            if depth.is_some() && *width != port.width {
                return Err(ParseError::Schema {
                    path: format!("tasks.{task}.fifos.{stream}"),
                    message: format!(
                        "stream `{stream}` of task `{task}` binds both {width}-bit and \
                         {}-bit child ports; every endpoint of a stream has one element width",
                        port.width
                    ),
                });
            }
            let Some((_, role)) = end else {
                continue;
            };
            // A present endpoint can itself have no frame.
            let slot = role.select(&mut *producer, &mut *consumer);
            if slot.replace(frame).is_some() {
                let action = role.select("produced", "consumed");
                return Err(ParseError::Schema {
                    path: format!("tasks.{task}.tasks.{child}[{index}].args.{name}"),
                    message: format!(
                        "stream `{stream}` of task `{task}` is {action} more than once"
                    ),
                });
            }
            // Endpoint metadata may be incomplete, but cannot override a binding.
            if let Some(end) = fifo.and_then(|f| f.endpoint(role)) {
                if end.0 != child || end.1 as usize != index {
                    let field = role.select("produced_by", "consumed_by");
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task}.fifos.{stream}.{field}"),
                        message: format!(
                            "stream `{stream}` names `{}[{}]` as its endpoint, but is bound \
                             to `{child}[{index}].{name}`",
                            end.0, end.1
                        ),
                    });
                }
            }
            if let (Some(a), Some(b)) = (producer.flatten(), consumer.flatten()) {
                if a != b {
                    return Err(ParseError::FrameChannel {
                        task: task.to_owned(),
                        stream: stream.to_owned(),
                        problem: format!(
                            "its producer moves frames of {a} elements and its consumer frames of {b}"
                        ),
                    });
                }
            }
        }
        // Include zero-argument calls and empty instance groups.
        for child in self.tasks.keys() {
            child_frames(child)?;
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::fixtures::{self, arg, hls};

    fn parse(graph: &Value) -> Result<TaskGraph, ParseError> {
        TaskGraph::from_json(&graph.to_string())
    }

    /// The same invalid graph must fail both at analysis and when the
    /// compiler or runtime reads a persisted work state.
    fn reject(graph: &Value, path: &str, detail: &str) {
        let state = json!({"version": crate::work_state::VERSION, "graph": graph, "flow": {}});
        for (prefix, error) in [
            ("", parse(graph).expect_err("invalid graph")),
            (
                "graph.",
                crate::WorkState::from_json(&state.to_string()).expect_err("invalid state"),
            ),
        ] {
            let message = error.to_string();
            assert!(
                message.contains(&format!("at {prefix}{path}:")) && message.contains(detail),
                "{message} for {graph}"
            );
        }
    }

    fn port(name: &str, cat: &str) -> Value {
        json!({"cat": cat, "name": name, "type": "int", "width": 32})
    }

    fn framed(name: &str, cat: &str, frame: u32) -> Value {
        let mut port = port(name, cat);
        port["frame"] = json!(frame);
        port
    }

    #[test]
    fn missing_schema_version_is_rejected_as_pre_versioning() {
        // A pre-versioning graph's invoke constants are strings that this
        // schema would silently read as wire names; refuse it like the
        // WorkState v4 bump refuses stale work states.
        let err = TaskGraph::from_json(r#"{"top": "T", "target": "xilinx-hls", "tasks": {}}"#)
            .expect_err("pre-versioning graph must be rejected");
        assert!(
            matches!(err, ParseError::OutdatedSchemaVersion { found: 1, .. }),
            "{err}"
        );
        assert!(err.to_string().contains("regenerate"), "{err}");
    }

    fn constant_graph(ctype: &str, width: u32, value: u64) -> Value {
        hls(
            "T",
            json!({
                "T": {"level": "upper", "tasks": {"A": [{"args": {
                    "n": {"arg": {"width": width, "value": value}, "cat": "scalar"}
                }}]}},
                "A": {"level": "lower", "ports": [
                    {"cat": "scalar", "name": "n", "type": ctype, "width": width}]}
            }),
        )
    }

    #[test]
    fn invalid_invoke_constant_is_rejected_at_the_boundary() {
        let mut graph = constant_graph("uint8_t", 8, 300);
        reject(&graph, "tasks.T.tasks.A.args.n", "invalid constant");
        graph["tasks"]["T"]["tasks"]["A"][0]["args"]["n"]["arg"]["width"] = json!(-1);
        reject(&graph, "tasks.T.tasks.A[0].args.n.arg.width", "u32");
    }

    #[test]
    fn forwarded_scalars_preserve_the_port_width() {
        let mut graph = constant_graph("tapa::u<32>", 32, 1);
        let top = &mut graph["tasks"]["T"];
        top["ports"] = json!([port("x", "scalar")]);
        top["tasks"]["A"][0]["args"]["n"] = arg("x", "scalar");
        parse(&graph).expect("an int can supply a 32-bit unsigned port");
        for width in [17, 64] {
            graph["tasks"]["T"]["ports"][0] = json!({
                "name": "x", "cat": "scalar", "type": format!("tapa::i<{width}>"), "width": width
            });
            reject(
                &graph,
                "tasks.T.tasks.A.args.n",
                &format!("parent scalar port `T.x` is {width} bits wide"),
            );
        }
    }

    #[test]
    fn invoke_constant_must_match_declared_scalar_port() {
        let valid = constant_graph("int", 32, 1);
        let graph = parse(&valid).expect("constant binds to an actual scalar port");
        let state = crate::WorkState::new(graph);
        assert_eq!(
            crate::WorkState::from_json(&serde_json::to_string(&state).expect("serialize state"))
                .expect("archived scalar constant remains valid"),
            state,
            "an actual scalar constant must survive archived-state parsing",
        );

        let path = "tasks.T.tasks.A.args.n";
        for category in ["istream", "ostream", "mmap", "async_mmap"] {
            let mut wrong_type = valid.clone();
            wrong_type["tasks"]["A"]["ports"][0]["cat"] = json!(category);
            reject(&wrong_type, path, "only scalar ports take constants");
        }
        let mut missing_task = valid.clone();
        missing_task["tasks"]
            .as_object_mut()
            .expect("tasks")
            .remove("A");
        reject(&missing_task, path, "no declared child port");

        let mut missing_port = valid.clone();
        missing_port["tasks"]["A"]["ports"] = json!([]);
        reject(&missing_port, path, "no declared child port");

        let mut wrong_port = valid.clone();
        wrong_port["tasks"]["A"]["ports"][0]["name"] = json!("other");
        reject(&wrong_port, path, "no declared child port");

        let mut wrong_width = valid.clone();
        wrong_width["tasks"]["T"]["tasks"]["A"][0]["args"]["n"]["arg"]["width"] = json!(8);
        reject(&wrong_width, path, "is 8 bits wide");

        for name in ["n[0]", "n[bad]"] {
            let mut indexed = valid.clone();
            let args = &mut indexed["tasks"]["T"]["tasks"]["A"][0]["args"];
            *args = json!({(name): args["n"]});
            reject(
                &indexed,
                &format!("tasks.T.tasks.A.args.{name}"),
                "no declared child port",
            );
        }
    }

    #[test]
    fn current_schema_version_is_accepted() {
        let g = TaskGraph::from_json(
            r#"{"schema_version": 4, "top": "T", "target": "xilinx-hls", "tasks": {
                "T": {"level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                      "readable_name": "T", "synth": "hls"}
            }}"#,
        )
        .unwrap();
        assert_eq!(g.schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn declared_top_must_name_a_task() {
        reject(&hls("T", json!({})), "top", "top task `T` is not declared");
    }

    #[test]
    fn newer_schema_version_is_rejected_with_regenerate_message() {
        let err = TaskGraph::from_json(
            r#"{"schema_version": 999, "top": "T", "target": "xilinx-hls", "tasks": {}}"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("999") && msg.contains("regenerate"), "{msg}");
    }

    #[test]
    fn parses_named_child_instances() {
        let graph = hls(
            "Top",
            json!({
                "Leaf": {"level": "lower", "ports": [], "tasks": {}, "fifos": {}},
                "Top": {"level": "upper", "ports": [], "fifos": {},
                    "tasks": {"Leaf": [{"name": "Leaf_0", "args": {}, "step": 0}]}}
            }),
        );
        parse(&graph).expect("graph parses");
    }

    #[test]
    fn every_invoked_task_must_be_declared_even_without_arguments() {
        let graph = hls(
            "Top",
            json!({
                "Top": {"level": "upper", "tasks": {"Missing": [{"args": {}}]}}
            }),
        );
        reject(
            &graph,
            "tasks.Top.tasks.Missing",
            "task `Top` invokes undeclared task `Missing`",
        );
    }

    #[test]
    fn a_leaf_cannot_hide_an_invocation_from_flattening() {
        let mut graph = hls(
            "Top",
            json!({
                "Top": {"level": "upper", "tasks": {"Leaf": [{"args": {}}]}},
                "Leaf": {"level": "lower", "tasks": {"Child": []}},
                "Child": {"level": "lower"}
            }),
        );
        parse(&graph).expect("an empty group invokes no task");
        graph["tasks"]["Leaf"]["tasks"]["Child"] = json!([{"args": {}}]);
        let detail = "leaf task `Leaf` cannot invoke task `Child`";
        reject(&graph, "tasks.Leaf.tasks.Child[0]", detail);

        let raw = serde_json::from_value(graph).expect("structurally valid graph");
        let error = crate::transforms::flatten(&raw).expect_err("would drop Child");
        assert!(error.to_string().contains(detail), "{error}");
    }

    #[test]
    fn recursive_task_hierarchies_are_rejected() {
        let graph = |edges: &[(&str, &str)]| {
            let mut tasks = json!({});
            for &(name, child) in edges {
                tasks[name] = json!({"level": "upper", "tasks": {(child): [{"args": {}}]}});
            }
            hls("A", tasks)
        };

        for (name, edges, cycle) in [
            ("self cycle", vec![("A", "A")], "A -> A"),
            (
                "multi-task cycle",
                vec![("A", "B"), ("B", "A")],
                "A -> B -> A",
            ),
        ] {
            let error = parse(&graph(&edges)).expect_err(name);
            assert!(
                error
                    .to_string()
                    .contains(&format!("task hierarchy contains a cycle: {cycle}")),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn indexed_frame_queries_preserve_branch_order_before_validation() {
        // Ring checks can visit a cycle before hierarchy validation. The
        // first frame reached depends on which task the query starts at.
        let upper = |other: &str, leaf: &str| {
            json!({"level": "upper", "ports": [port("q", "istream")], "tasks": {
                (other): [{"args": {"q": arg("q", "istream")}}],
                (leaf): [{"args": {"q": arg("q", "iframes")}}]
            }})
        };
        let graph: TaskGraph = serde_json::from_value(hls(
            "A",
            json!({
                "A": upper("B", "X"), "B": upper("A", "Y"),
                "X": {"level": "lower", "ports": [framed("q", "iframes", 4)]},
                "Y": {"level": "lower", "ports": [framed("q", "iframes", 8)]}
            }),
        ))
        .unwrap();
        let mut frame = graph.indexed_view_frames();
        assert_eq!(frame("A", "q"), Some(8));
        assert_eq!(frame("A", "missing"), None);
        assert_eq!(frame("B", "q"), Some(4));
    }

    #[test]
    fn missing_root_target_rejected() {
        // The flow target is required at the root now that it is the single
        // home for the vendor flow (analyze injects it before parsing).
        let err = TaskGraph::from_json(
            r#"{"schema_version":4,"cflags":[],"top":"T","tasks":{"T":{"srcs":["T.cpp"],"include_dirs":[],"defines":[],"level":"upper","synth":"hls","readable_name":"T","ports":[],"tasks":{},"fifos":{}}}}"#,
        )
        .expect_err("missing root `target` must fail");
        assert!(
            err.to_string().contains("target"),
            "error must point at the missing target field; got {err}",
        );
    }

    #[test]
    fn a_stream_must_hold_a_whole_frame_through_upper_tasks() {
        // Leaf's frame reaches T's stream `q` through Mid's port `out`.
        let graph = |depth: u32| {
            hls(
                "T",
                json!({
                    "T": {"level": "upper", "tasks": {
                        "Mid": [{"args": {"out": arg("q", "ostream")}}],
                        "Sink": [{"args": {"in": arg("q", "istream")}}]
                    }, "fifos": {"q": {"depth": depth, "produced_by": ["Mid", 0],
                                       "consumed_by": ["Sink", 0]}}},
                    "Mid": {"level": "upper", "ports": [port("out", "ostream")],
                        "tasks": {"Leaf": [{"args": {"out": arg("out", "ostream")}}]}},
                    "Leaf": {"level": "lower", "ports": [framed("out", "ostream", 8)]},
                    "Sink": {"level": "lower", "ports": [port("in", "istream")]}
                }),
            )
        };
        let error = parse(&graph(4)).expect_err("a frame of 8 in depth 4");
        let message = error.to_string();
        assert!(
            message.contains("stream `q` of task `T` has depth 4"),
            "{message}"
        );
        assert!(message.contains("`Mid.out` moves frames of 8"), "{message}");
        parse(&graph(8)).expect("depth 8 holds a frame of 8");
    }

    #[test]
    fn a_task_named_after_a_support_module_is_rejected() {
        let graph = |name: &str| hls(name, json!({(name): {"level": "lower"}}));
        for name in ["fifo", "relay_station", "axi_crossbar_2x1"] {
            let message = parse(&graph(name)).expect_err(name).to_string();
            assert!(message.contains(&format!("module `{name}`")), "{message}");
        }
        for name in ["fifos", "axi_crossbar_2", "axi_crossbar_axb"] {
            parse(&graph(name)).expect(name);
        }
    }

    #[test]
    fn a_named_argument_binds_a_declared_port_of_its_category() {
        // `Child` takes the scalar `n` and the stream array `in`; `T` binds
        // `bound` to `child_port` with category `cat`.
        let graph = |child_port: &str, bound: &str, cat: &str, count: Option<u32>| {
            let mut channels = port("in", "istreams");
            if let Some(count) = count {
                channels["chan_count"] = json!(count);
            }
            hls(
                "T",
                json!({
                    "T": {"level": "upper", "ports": [port("s", "istream")],
                        "tasks": {"Child": [{"args": {(child_port): arg(bound, cat)}}]},
                        "fifos": {"s": {"consumed_by": ["Child", 0]}, "q": {"depth": 2}}},
                    "Child": {"level": "lower", "ports": [
                        port("n", "scalar"), channels, port("out", "ostream")]}
                }),
            )
        };
        parse(&graph("in[1]", "s", "istream", Some(2))).expect("an in-range channel of `in`");
        parse(&graph("in[0]", "s", "istream", None))
            .expect("an archived stream array without a count has one channel");
        for (port, bound, cat, problem) in [
            (
                "in[00]",
                "s",
                "istream",
                "`Child` declares no port `in[00]`",
            ),
            ("in[2]", "s", "istream", "`Child` declares no port `in[2]`"),
            (
                "in[bad]",
                "s",
                "istream",
                "`Child` declares no port `in[bad]`",
            ),
            ("m", "s", "scalar", "`Child` declares no port `m`"),
            (
                "n",
                "s",
                "istream",
                "a `istream` argument cannot bind the `scalar` port `Child.n`",
            ),
            (
                "in[0]",
                "missing",
                "istream",
                "`T` declares no port or FIFO `missing`",
            ),
            (
                "n",
                "s",
                "scalar",
                "a `scalar` argument cannot bind the `istream` parent port `T.s`",
            ),
            (
                "n",
                "q",
                "scalar",
                "a `scalar` argument cannot bind the FIFO `T.q`",
            ),
            (
                "out",
                "s",
                "ostream",
                "a `ostream` argument cannot bind the `istream` parent port `T.s`",
            ),
        ] {
            let message = parse(&graph(port, bound, cat, Some(2)))
                .expect_err(port)
                .to_string();
            assert!(
                message.contains(&format!("tasks.T.tasks.Child.args.{port}"))
                    && message.contains(problem),
                "{message}"
            );
        }
    }

    #[test]
    fn stream_bindings_have_one_reader_writer_and_element_width() {
        let graph = || {
            hls(
                "Top",
                json!({
                    "Top": {"level": "upper",
                        "ports": [{"cat": "istreams", "name": "arrays", "type": "int",
                                   "width": 32, "chan_count": 1}],
                        "tasks": {
                            "FrameSink": [{"args": {"in": arg("arrays[0]", "iframes")}}],
                            "Producer": [{"args": {"out": arg("q", "ostream")}}],
                            "Sink": [{"args": {"in": arg("q", "istream")}}]
                        },
                        "fifos": {
                            "arrays[0]": {"consumed_by": ["FrameSink", 0]},
                            "q": {"depth": 4, "produced_by": ["Producer", 0], "consumed_by": ["Sink", 0]}
                        }},
                    "FrameSink": {"level": "lower", "ports": [framed("in", "iframes", 4)]},
                    "Producer": {"level": "lower", "ports": [port("out", "ostream")]},
                    "Sink": {"level": "lower", "ports": [port("in", "istream")]}
                }),
            )
        };
        parse(&graph()).expect("matching stream widths");

        // A second invoke cannot reuse the same channel, including a
        // stream-array element already bound to a frame view.
        for (task, port, cat, stream, action) in [
            ("Sink", "in", "istream", "arrays[0]", "consumed"),
            ("Producer", "out", "ostream", "q", "produced"),
        ] {
            let mut extra = graph();
            extra["tasks"]["Top"]["tasks"][task]
                .as_array_mut()
                .unwrap()
                .push(json!({"args": {port: arg(stream, cat)}}));
            reject(
                &extra,
                &format!("tasks.Top.tasks.{task}[1].args.{port}"),
                &format!("stream `{stream}` of task `Top` is {action} more than once"),
            );
        }

        // A spelling alias must not give channel zero a second consumer.
        let mut alias = graph();
        alias["tasks"]["Top"]["tasks"]["Sink"][0]["args"]["in"]["arg"] = json!("arrays[00]");
        reject(
            &alias,
            "tasks.Top.tasks.Sink.args.in",
            "declares no port or FIFO `arrays[00]`",
        );

        let mut frame = graph();
        frame["tasks"]["FrameSink"]["ports"][0]["width"] = json!(64);
        reject(
            &frame,
            "tasks.Top.tasks.FrameSink.args.in",
            "`FrameSink.in` has 64-bit elements",
        );

        let mut fifo = graph();
        fifo["tasks"]["Sink"]["ports"][0]["width"] = json!(64);
        reject(
            &fifo,
            "tasks.Top.fifos.q",
            "binds both 32-bit and 64-bit child ports",
        );
    }

    #[test]
    fn an_upper_task_takes_a_whole_mmaps_or_hmap_of_its_shape() {
        // `T` hands its mmaps `a` (2 regions) and its hmap `h` (2 channels of
        // 1024 elements) to the upper task `Mid`, whose hmap port `g` has
        // `chan_size` elements a channel.
        let mmap = |name: &str| json!({"cat": "mmap", "name": name, "type": "int*", "width": 32});
        let hmap = |name: &str, size: u32| {
            let mut p = mmap(name);
            p["chan_count"] = json!(2);
            p["chan_size"] = json!(size);
            p
        };
        let graph = |bound: &str, size: u32| {
            hls(
                "T",
                json!({
                    "T": {"level": "upper", "ports": [mmap("a[0]"), mmap("a[1]"), hmap("h", 1024)],
                        "tasks": {"Mid": [{"args": {
                            "m[0]": arg("a[0]", "mmap"), "m[1]": arg("a[1]", "mmap"), "g": arg(bound, "mmap")
                        }}]}},
                    "Mid": {"level": "upper", "ports": [mmap("m[0]"), mmap("m[1]"), hmap("g", size)]}
                }),
            )
        };
        parse(&graph("h", 1024)).expect("an mmaps and an hmap of its shape");
        for (bound, chan_size) in [("h", 2048), ("a[0]", 1024)] {
            let message = parse(&graph(bound, chan_size))
                .expect_err(bound)
                .to_string();
            assert!(
                message.contains("tasks.T.tasks.Mid.args.g")
                    && message.contains(&format!(
                        "the hmap port `Mid.g` takes an hmap of its own shape, which `T.{bound}` \
                         is not"
                    )),
                "{message}"
            );
        }
    }

    #[test]
    fn a_port_of_width_zero_is_rejected() {
        let graph = |width: u32| {
            hls(
                "T",
                json!({
                    "T": {"level": "lower", "ports": [
                        {"cat": "scalar", "name": "n", "type": "int", "width": width}]}
                }),
            )
        };
        let error = parse(&graph(0)).expect_err("a zero-width port cannot be represented in RTL");
        assert!(
            error.to_string().contains("at tasks.T.ports[0].width")
                && error
                    .to_string()
                    .contains("port `n` of task `T` has width 0"),
            "{error}"
        );
        parse(&graph(1)).expect("a one-bit port");
    }

    #[test]
    fn plio_ports_must_have_a_legal_beat_before_axis_lowering() {
        // A projected PLIO on an HLS top also reaches kernel.xml generation.
        let graph = |cat: &str, width: u32, beat: u32| {
            let mut p = port("q", cat);
            p["width"] = json!(width);
            p["aie_plio"] = json!(beat);
            let tasks = json!({"T": {"level": "upper", "ports": [p]}});
            fixtures::graph("T", Target::XilinxVitis, tasks)
        };
        let field = "tasks.T.ports[0].aie_plio";
        for beat in [16, 96] {
            reject(&graph("istream", 32, beat), field, "expected 32, 64 or 128");
        }
        for (cat, width) in [("istream", 8), ("scalar", 32)] {
            reject(&graph(cat, width, 64), field, "whole 32-bit words");
        }
        let valid = parse(&graph("istream", 96, 64)).expect("three words per element");
        assert_eq!(valid.tasks["T"].ports[0].plio_axis_width(), Some(32));
    }

    #[test]
    fn a_stream_of_depth_zero_is_rejected() {
        let graph = |depth: u32| {
            hls(
                "T",
                json!({
                    "T": {"level": "upper", "ports": [port("s", "scalar")],
                        "tasks": {"P": [{"args": {"s": arg("q", "ostream")}}],
                                  "C": [{"args": {"s": arg("q", "istream")}}]},
                        "fifos": {"q": {"depth": depth, "produced_by": ["P", 0], "consumed_by": ["C", 0]}}},
                    "P": {"level": "lower", "ports": [port("s", "ostream")]},
                    "C": {"level": "lower", "ports": [port("s", "istream")]}
                }),
            )
        };
        let message = parse(&graph(0))
            .expect_err("a stream of depth 0")
            .to_string();
        assert!(
            message.contains("tasks.T.fifos.q.depth") && message.contains("depth 0"),
            "{message}"
        );
        parse(&graph(1)).expect("a stream of depth 1");
    }

    #[test]
    fn a_frame_size_belongs_to_a_leaf_and_is_required_for_frame_views() {
        let graph = |frame: u32| {
            hls(
                "T",
                json!({
                    "T": {"level": "upper",
                        "tasks": {"P": [{"args": {"o": arg("q", "oframes")}}],
                                  "C": [{"args": {"i": arg("q", "istream")}}]},
                        "fifos": {"q": {"depth": 2, "produced_by": ["P", 0], "consumed_by": ["C", 0]}}},
                    "P": {"level": "lower", "ports": [framed("o", "oframes", frame)]},
                    "C": {"level": "lower", "ports": [port("i", "istream")]}
                }),
            )
        };
        let field = "tasks.P.ports[0].frame";
        reject(&graph(0), field, "moves frames of 0 elements");
        let mut missing = graph(2);
        missing["tasks"]["P"]["ports"][0]["frame"] = Value::Null;
        reject(&missing, field, "has no frame size");
        for (level, cat) in [
            ("upper", "oframes"),
            ("upper", "ostream"),
            ("lower", "ostreams"),
            ("lower", "scalar"),
            ("lower", "mmap"),
        ] {
            let mut misplaced = graph(2);
            misplaced["tasks"]["P"]["level"] = json!(level);
            misplaced["tasks"]["P"]["ports"][0]["cat"] = json!(cat);
            reject(&misplaced, field, "only a leaf's frame port");
        }
        let graph = parse(&graph(2)).expect("a frame of 2");
        let channel = crate::task::PortDeclarations::of_tasks(&graph.tasks).fifo_bindings(
            &graph,
            "T",
            &graph.tasks["T"],
        )["q"]
            .frame
            .expect("a channel");
        assert_eq!((channel.frame, channel.banks), (2, 2));
    }

    #[test]
    fn rings_require_a_top_frame_stream_and_power_of_two_slots() {
        let graph = |slots: u32| {
            let mut input = port("in", "istream");
            input["ring"] = json!(slots);
            fixtures::graph(
                "Top",
                Target::XilinxVitis,
                json!({
                    "Top": {"level": "upper", "ports": [input],
                        "tasks": {"Leaf": [{"args": {"in": arg("in", "istream")}}]},
                        "fifos": {"in": {"consumed_by": ["Leaf", 0]}}},
                    "Leaf": {"level": "lower", "ports": [framed("in", "istream", 8)]}
                }),
            )
        };

        for slots in [0, 3, 1 << 31] {
            let malformed = graph(slots);
            reject(
                &malformed,
                "tasks.Top.ports[0].ring",
                &format!("has {slots} slots"),
            );
        }
        for slots in [1, 4, 1 << 30] {
            parse(&graph(slots)).expect("a power-of-two ring size");
        }

        // The last three IDs belong to the ring's control registers.
        let mut wide = graph(4);
        let mut memory = port("mem", "mmap");
        memory["chan_count"] = json!(u32::MAX - 3);
        memory["chan_size"] = json!(1);
        wide["tasks"]["Top"]["ports"]
            .as_array_mut()
            .unwrap()
            .push(memory);
        parse(&wide).expect("last register at u32::MAX");
        wide["tasks"]["Top"]["ports"][1]["chan_count"] = json!(u32::MAX - 2);
        reject(&wide, "tasks.Top.ports", "4294967296 for `in_ring_shape`");

        let mut ring = parse(&graph(4)).expect("graph").rings().remove(0);
        assert_eq!(ring.byte_len(32).expect("4 slots of 8 words"), 128);
        ring.byte_len(7).expect_err("a sub-byte ring element");
        ring.frame = 1 << 30;
        ring.slots = 1 << 30;
        ring.byte_len(512)
            .expect_err("ring exceeds the host address range");

        let mut non_top = graph(4);
        non_top["tasks"]["Top"]["ports"][0]
            .as_object_mut()
            .expect("top port")
            .remove("ring");
        non_top["tasks"]["Leaf"]["ports"][0]["ring"] = json!(4);
        reject(
            &non_top,
            "tasks.Leaf.ports[0].ring",
            "only a stream port of the upper top task",
        );

        let mut no_frame = graph(4);
        no_frame["tasks"]["Leaf"]["ports"][0]
            .as_object_mut()
            .expect("leaf port")
            .remove("frame");
        reject(&no_frame, "tasks.Top.ports[0].ring", "reaches a frame port");

        let mut upper_frame = no_frame;
        upper_frame["tasks"]["Top"]["ports"][0]["frame"] = json!(8);
        reject(
            &upper_frame,
            "tasks.Top.ports[0].ring",
            "reaches a frame port",
        );

        for target in ["xilinx-hls", "xilinx-slash"] {
            let mut non_vitis = graph(4);
            non_vitis["target"] = json!(target);
            reject(
                &non_vitis,
                "tasks.Top.ports[0].ring",
                "rings exist only in `xilinx-vitis` graphs",
            );
        }
    }

    #[test]
    fn an_async_mmap_element_is_a_power_of_two_of_bytes() {
        let graph = |width: u32| {
            hls(
                "L",
                json!({
                    "L": {"level": "lower", "ports": [
                        {"cat": "async_mmap", "name": "mem", "type": "Elem", "width": width}]}
                }),
            )
        };
        for (width, padded) in [(96, 128), (24, 32), (1, 8)] {
            let message = parse(&graph(width))
                .expect_err("not a power of two of bytes")
                .to_string();
            assert!(
                message.contains("tasks.L.ports[0].width")
                    && message.contains(&format!("pad the element type to {padded} bits")),
                "{message}"
            );
        }
        let message = parse(&graph(u32::MAX))
            .expect_err("an unrepresentable next power of two must be rejected without a panic")
            .to_string();
        assert!(
            message.contains("tasks.L.ports[0].width")
                && message.contains("power-of-two width representable in 32 bits"),
            "{message}"
        );
        for width in [8, 128, 512] {
            parse(&graph(width)).expect("a power of two of bytes");
        }
    }

    #[test]
    fn feedback_fifo_resolves_both_ports_of_one_instance() {
        // The graph for invoke(Feedback, q, q). Only the writer moves frames.
        let graph = |input: ArgCategory, frame: Option<u32>| {
            hls(
                "Top",
                json!({
                    "Top": {"level": "upper", "tasks": {"Feedback": [{"args": {
                        "in": {"arg": "q", "cat": input}, "out": arg("q", "oframes")
                    }}]}, "fifos": {"q": {"depth": 16, "produced_by": ["Feedback", 0],
                                         "consumed_by": ["Feedback", 0]}}},
                    "Feedback": {"level": "lower", "ports": [
                        {"name": "in", "cat": input, "type": "int", "width": 32, "frame": frame},
                        framed("out", "oframes", 8)]}
                }),
            )
        };
        let mixed = parse(&graph(ArgCategory::Istream, None)).expect("feedback");
        assert_eq!(
            crate::task::PortDeclarations::of_tasks(&mixed.tasks).fifo_bindings(
                &mixed,
                "Top",
                &mixed.tasks["Top"]
            )["q"]
                .frame,
            Some(FrameChannel {
                frame: 8,
                banks: 2,
                producer_view: true,
                consumer_view: false
            }),
            "the writer's frame view and reader's element port share one channel",
        );
        let error = parse(&graph(ArgCategory::Iframes, Some(4)))
            .expect_err("the reader and writer of a feedback FIFO must agree on frame size");
        assert!(matches!(error, ParseError::FrameChannel { .. }), "{error}");
    }

    #[test]
    fn a_ring_reaches_a_pl_leafs_frame_port_through_upper_tasks() {
        // What tapacc emits for a Vitis top whose stream arguments reach a PL
        // leaf's `[[tapa::frame(64)]]` stream ports through `Mid`.
        let invoke = |input: &str, output: &str| {
            json!([{"args": {
                "in": arg(input, "istream"), "out": arg(output, "ostream")
            }}])
        };
        let graph = fixtures::graph(
            "Top",
            Target::XilinxVitis,
            json!({
                "Top": {"level": "upper", "tasks": {"Mid": invoke("rows", "cols")}, "ports": [
                    {"cat": "istream", "name": "rows", "type": "float", "width": 32, "ring": 4},
                    {"cat": "ostream", "name": "cols", "type": "float", "width": 32, "ring": 8}]},
                "Mid": {"level": "upper", "tasks": {"Turn": invoke("in", "out")}, "ports": [
                    {"cat": "istream", "name": "in", "type": "float", "width": 32},
                    {"cat": "ostream", "name": "out", "type": "float", "width": 32}]},
                "Turn": {"level": "lower", "ports": [
                    {"cat": "istream", "name": "in", "type": "float", "width": 32, "frame": 64},
                    {"cat": "ostream", "name": "out", "type": "float", "width": 32, "frame": 64}]}
            }),
        );
        let graph = parse(&graph).expect("graph");
        let rings: Vec<_> = graph
            .rings()
            .into_iter()
            .map(|r| (r.port, r.input, r.frame, r.slots))
            .collect();
        assert_eq!(
            rings,
            [
                ("rows".to_string(), true, 64, 4),
                ("cols".to_string(), false, 64, 8)
            ]
        );
    }

    #[test]
    fn a_frame_port_reaches_a_frame_channel_whose_ends_agree_on_the_frame() {
        // T streams `q` from `Src.out` to `Dst.in`.
        let pair = |out: Value, input: Value, synth: &str| {
            json!({
                "T": {"level": "upper", "tasks": {
                    "Src": [{"args": {"out": {"arg": "q", "cat": out["cat"]}}}],
                    "Dst": [{"args": {"in": {"arg": "q", "cat": input["cat"]}}}]
                }, "fifos": {"q": {"depth": 16, "produced_by": ["Src", 0], "consumed_by": ["Dst", 0]}}},
                "Src": {"level": "lower", "ports": [out]},
                "Dst": {"level": "lower", "synth": synth, "ports": [input]}
            })
        };
        let check = |tasks| parse(&hls("T", tasks));
        let rejects = |tasks, needle: &str| {
            let message = check(tasks).expect_err("rejected").to_string();
            assert!(message.contains(needle), "{message}");
        };
        let writer = || framed("out", "oframes", 8);
        let reader = || framed("in", "iframes", 8);
        check(pair(writer(), port("in", "istream"), "hls")).expect("view to stream");
        check(pair(port("out", "ostream"), reader(), "aie")).expect("PLIO into an AIE view");
        rejects(
            pair(writer(), framed("in", "iframes", 4), "hls"),
            "stream `q` of task `T` cannot be a frame channel: its producer moves frames of 8 \
             elements and its consumer frames of 4",
        );
        // Missing metadata cannot hide an incompatible frame. An
        // explicit endpoint must identify the instance that binds it.
        let mut partial = pair(writer(), reader(), "hls");
        partial["T"]["fifos"]["q"]["consumed_by"] = Value::Null;
        check(partial.clone()).expect("matching frames with partial metadata");
        partial["Dst"]["ports"][0]["frame"] = json!(4);
        rejects(partial, "consumer frames of 4");
        let mut stale = pair(writer(), reader(), "hls");
        stale["T"]["fifos"]["q"]["produced_by"] = json!(["Src", 1]);
        reject(
            &hls("T", stale),
            "tasks.T.fifos.q.produced_by",
            "bound to `Src[0].out`",
        );

        // A PL frame port at a PLIO gets its channel in the PL kernel's top.
        check(pair(writer(), port("in", "istream"), "aie")).expect("PL view into a PLIO");

        // `Dst` hands its own port to `View`, or a stream it never declares.
        let through = |stream: &str| {
            let mut tasks = pair(port("out", "ostream"), port("in", "istream"), "hls");
            tasks["Dst"]["level"] = json!("upper");
            tasks["Dst"]["tasks"] = json!({"View": [{"args": {"in": arg(stream, "iframes")}}]});
            tasks["View"] = json!({"level": "lower", "ports": [reader()]});
            tasks
        };
        let g = check(through("in")).expect("a view through an upper task");
        assert_eq!(g.view_frame("Dst", "in"), Some(8));
        assert_eq!(g.view_frame("Src", "out"), None);
        rejects(
            through("z"),
            "`z` is bound to `in`, but `Dst` declares no port or FIFO `z`",
        );

        // A leaf top has no task to hold a frame channel.
        rejects(
            json!({"T": {"level": "lower", "ports": [reader()]}}),
            "a top task's frame port has no task to hold its frame channel",
        );
    }
}
