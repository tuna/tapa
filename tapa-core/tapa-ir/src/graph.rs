//! Root task-graph container.
//!
//! `TaskGraph` is the single root type for both the `tapacc` output and the
//! post-synthesis design model; it is persisted inside the work dir's
//! `tapa.json`, which `tapa pack` copies verbatim into the `.zip` archive for
//! `frt-cosim` to read back.
//! Field declaration order is stable so serializing re-emits keys
//! deterministically; `tasks` uses [`BTreeMap`] so keys come out
//! alphabetically, matching the sorted order `tapa analyze` writes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::error::ParseError;
use crate::instance::{Arg, ArgSource, WireValue};
use crate::port::{ArgCategory, Port};
use crate::target::Target;
use crate::task::{Invocation, PortDeclarations, Task, TaskLevel};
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

/// Every ring needs a name with this suffix, either for its shape register
/// or for the user argument that forced the register to be renamed.
pub const RING_SHAPE_SUFFIX: &str = "_ring_shape";

/// The registers of the ring of the top's port `port`.
///
/// In order: frames the host has moved, frames the kernel has moved, and
/// the ring's shape (the frame's elements in the low word, the slots in the
/// high word, whose top bit is set when the kernel reads the frames).
#[must_use]
pub fn ring_registers(port: &str) -> [RingRegister; 3] {
    let port = crate::port::rtl_array_name(port);
    let register = |suffix: &str, bits, host_writes| RingRegister {
        name: format!("{port}{suffix}"),
        bits,
        host_writes,
    };
    [
        register("_host_frames", 32, true),
        register("_kernel_frames", 32, false),
        register(RING_SHAPE_SUFFIX, 64, false),
    ]
}

/// The PLIO between the ring of a PL-less top's stream argument `port` and
/// the AI Engine graph (see [`crate::RingPlio`]): the name of the graph's
/// PLIO and of the PL kernel's AXIS port.
#[must_use]
pub fn ring_plio(port: &str) -> String {
    format!("{}_plio", crate::port::rtl_array_name(port))
}

/// The PLIO carrying the frame count of the output ring of `port` (see
/// [`crate::RingPlio::Count`]).
#[must_use]
pub fn ring_count_plio(port: &str) -> String {
    format!("{}_count", crate::port::rtl_array_name(port))
}

/// The Verilog modules TAPA ships beside the RTL of every design.
///
/// They are `tapa-codegen`'s support assets. A task's RTL module takes the
/// task's name, so a task may take none of these names.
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
    "fifo_fwd",
    "fifo_reg",
    "fifo_srl",
    "fifo_srl_almost_full_internal",
    "frame_channel",
    "frame_ring",
    "generate_last",
    "priority_encoder",
    "relay_station",
    "ring_count",
    "stream_to_axis_adapter",
    "tapa_axi_crossbar_path",
    "tapa_axi_register_channel",
    "tapa_control_pipeline",
    "tapa_control_pipeline_stage",
    "tapa_global_controller",
    "tapa_hs_pipeline",
    "tapa_hs_pipeline_body",
    "tapa_hs_pipeline_head",
    "tapa_hs_pipeline_head_gate",
    "tapa_local_controller",
];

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
    /// Compilation flow shared by the whole graph. See [`Target::as_str`].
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
    /// a missing internal endpoint reference, a stream with duplicate
    /// readers or writers, contradictory endpoint references or mismatched
    /// element widths, a scalar or memory element forwarded at a different width,
    /// an AI Engine stream or asynchronous memory port
    /// that cannot carry whole 32-bit words, an invalid PLIO setting, a kernel
    /// argument ID that exceeds 32 bits, a zero-width port, a stream array
    /// without a channel count or bound without an index, a stream of depth 0,
    /// a misplaced ring or one whose slot count is not a nonzero power of two,
    /// an `async_mmap` element that cannot fit exactly one AXI beat, a frame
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
        let mut ports = PortDeclarations::default();
        self.walk_hierarchy(
            self.tasks.keys().map(String::as_str),
            |task| task.tasks.keys(),
            |name, task, frames| self.validate_task(name, task, &mut ports, frames),
        )?;
        crate::port::checked_kernel_arg_count(&top.ports, self.target).map_err(|message| {
            ParseError::Schema {
                path: format!("tasks.{}.ports", self.top),
                message,
            }
        })?;
        Ok(())
    }

    /// Resolve each task against its already indexed children. Check rings
    /// against the same frames that determine the required FIFO depths.
    fn validate_task<'g>(
        &self,
        name: &'g str,
        task: &'g Task,
        ports: &mut PortDeclarations<'g>,
        children: &PortFrames<'g>,
    ) -> Result<BTreeMap<&'g str, u32>, ParseError> {
        if SUPPORT_MODULES.contains(&name) {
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
            port.check_width(name, task)
                .map_err(|e| issue(index, "width", e))?;
            port.validate_channels(name, index)?;
            port.requested_plio(name, &port.name)
                .map_err(|e| issue(index, "aie_plio", e.0))?;
        }
        // A writer to a zero-depth FIFO could never write.
        if let Some((stream, _)) = task.fifos.iter().find(|(_, f)| f.depth == Some(0)) {
            return Err(ParseError::Schema {
                path: format!("tasks.{name}.fifos.{stream}.depth"),
                message: format!(
                    "stream `{stream}` of task `{name}` has depth 0; a \
                     stream holds at least one element"
                ),
            });
        }
        let mut frames = task.validate_bindings(name, ports, children)?;
        for (index, port) in task.ports.iter().enumerate() {
            if let Some(message) = self.ring_problem(name, task, port, &frames) {
                return Err(issue(index, "ring", message));
            }
            if name == self.top && port.cat.is_frames() {
                return Err(ParseError::FrameChannel {
                    task: name.to_owned(),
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
                Some(0) => "moves frames of 0 elements; a frame holds at least one",
                None if port.cat.is_frames() => "has no frame size",
                Some(_) if !accepts_frame => {
                    "has a frame size, but only a leaf's frame port or single stream \
                     can declare one"
                }
                Some(frame) => {
                    frames.insert(port.name.as_str(), frame);
                    continue;
                }
                None => continue,
            };
            let message = format!("port `{}` of task `{name}` {problem}", port.name);
            return Err(issue(index, "frame", message));
        }
        Ok(frames)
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
        frames: &BTreeMap<&str, u32>,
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
                .all(|lane| frames.contains_key(lane.as_ref()));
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
        self.frame_lookup()(task, port, None)
    }

    /// Build a lookup for repeated [`Self::view_frame`] queries. Reuse each
    /// forwarding chain across lookups.
    pub fn indexed_view_frames(&self) -> impl FnMut(&str, &str) -> Option<u32> + '_ {
        let mut frame = self.frame_lookup();
        move |task, port| frame(task, port, None)
    }

    pub(crate) fn frame_lookup(&self) -> impl FnMut(&str, &str, Option<&Port>) -> Option<u32> + '_ {
        let mut query = self.frame_index(false);
        move |task, port, declaration| query(task, port, declaration, &mut None)
    }

    /// Only a ring can also reach a leaf stream carrying `[[tapa::frame(N)]]`.
    /// Its first lookup may narrow the remaining lanes to bound channels.
    fn frame_index(
        &self,
        ring: bool,
    ) -> impl FnMut(&str, &str, Option<&Port>, &mut Option<Vec<u32>>) -> Option<u32> + '_ {
        let mut indexes = BTreeMap::new();
        // Each visited task has one contiguous range of results, indexed
        // like its forwarding edges. A cached miss is distinct from unvisited.
        let mut resolved = Vec::new();
        let mut path = Vec::new();
        let mut pending = Vec::new();
        move |task, port, mut declaration, bound| {
            let mut next = Some((task, port));
            let mut frame = None;
            let mut linear = true;
            pending.clear();
            while let Some((task, port)) = next.take().or_else(|| pending.pop()) {
                let Some((key, def)) = self.tasks.get_key_value(task) else {
                    continue;
                };
                // A single visit to a definition needs no declaration index.
                let hint = declaration.take();
                let mut own = hint;
                let (ports, links) = indexes.entry(key).or_insert_with(|| {
                    own = own.or_else(|| def.port(port));
                    (None, None)
                });
                let Some(own) =
                    own.or_else(|| ports.get_or_insert_with(|| def.indexed_ports())(port))
                else {
                    continue;
                };
                let leaf = def.level == TaskLevel::Lower;
                if own.cat.is_frames() || (ring && leaf) {
                    frame = own.frame;
                } else if !leaf && own.cat.is_stream() {
                    let (base, edges) = links.get_or_insert_with(|| {
                        let base = resolved.len();
                        let edges = def.forwarded_ports();
                        resolved.resize(base + edges.len(), None);
                        (base, edges)
                    });
                    if ring && hint.is_some() && bound.is_none() {
                        *bound = bound_lanes(own, edges);
                    }
                    let start = edges.partition_point(|(source, ..)| *source < port);
                    let mut hits = edges[start..]
                        .iter()
                        .take_while(|(s, ..)| *s == port)
                        .map(|(_, _, link)| link);
                    let Some(link) = hits.next() else {
                        continue;
                    };
                    let index = *base + start;
                    if let Some(known) = resolved[index] {
                        frame = known;
                    } else {
                        // Avoid following a cycle back through an active port.
                        resolved[index] = Some(None);
                        path.push(index);
                        next = Some(*link);
                        // Pop siblings in declaration order, before older branches.
                        let first = pending.len();
                        pending.extend(hits.copied());
                        linear &= pending.len() == first;
                        pending[first..].reverse();
                    }
                }
                if frame.is_some() {
                    break;
                }
            }
            // The first reachable frame on a malformed branch can depend on
            // where the search started. Only a single chain shares one result.
            while let Some(index) = path.pop() {
                resolved[index] = linear.then_some(frame);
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
        let mut frame = self.frame_index(true);
        let mut rings = Vec::new();
        for port in &top.ports {
            let Some(slots) = port.ring else { continue };
            // A leaf has no forwarding edges. Only its annotation applies.
            if top.level == TaskLevel::Lower && port.frame.is_none() {
                continue;
            }
            let mut names = port.stream_names();
            let mut bound: Option<Vec<u32>> = None;
            while let Some(name) = match &mut bound {
                None => names.next(),
                Some(lanes) => lanes.pop().map(|i| Cow::Owned(port.indexed_stream(i))),
            } {
                if let Some(size) = frame(&self.top, &name, Some(port), &mut bound).or(port.frame) {
                    rings.push(Ring {
                        input: port.cat.is_input_stream(),
                        frame: size,
                        port: name.into_owned(),
                        slots,
                    });
                }
            }
        }
        rings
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
    /// completed summaries. After each callback, check its stream bindings
    /// against the same graph. Missing definitions are left to invocation
    /// validation. An explicit stack keeps deep hierarchies off the call stack.
    ///
    /// # Errors
    /// Returns the callback's first error or reports a hierarchy cycle, a leaf
    /// invoking a child, an invalid stream array binding, a missing forwarded
    /// argument or a binding without its internal FIFO reference.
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
        // A typed graph may bypass JSON validation or label a lane as a scalar.
        // Narrow by declaration first. Only index the two ends of a possible
        // array binding, keeping exact declarations authoritative.
        fn stem(name: &str) -> &str {
            name.split_once('[').map_or(name, |(base, _)| base)
        }
        let mut arrays = BTreeSet::new();
        let mut indexed = BTreeSet::new();
        let mut ports = PortDeclarations::default();
        self.walk_hierarchy(roots, edges, |name, task, children| {
            for (index, port) in task.ports.iter().enumerate() {
                port.validate_channels(name, index)?;
                if port.stream_channels().is_some() {
                    arrays.insert((name, stem(&port.name)));
                }
            }
            let result = summarize(name, task, children)?;
            // A forwarded stream can have no FIFO entry. Its reader and writer
            // still have to be unique before flattening or wiring the calls.
            task.check_streams(name, |raw @ ((child, ..), formal, arg), fifo| {
                if arrays.is_empty()
                    || !(arrays.contains(&(child, stem(formal)))
                        || arg
                            .name()
                            .is_some_and(|s| arrays.contains(&(name, stem(s)))))
                {
                    return Ok(None);
                }
                for key in [name, child].into_iter().filter(|k| indexed.insert(*k)) {
                    if let Some(definition) = self.tasks.get(key) {
                        ports.add(key, definition);
                    }
                }
                let binding = ports.binding(name, raw);
                // A local FIFO with storage can own an array-like name.
                let forwarded = |source: &str| {
                    ports.is_array(name, source, binding.parent_port)
                        && (binding.parent_port.is_some() || fifo.is_none_or(|f| f.depth.is_none()))
                };
                if ports.is_array(child, formal, binding.port) || arg.name().is_some_and(forwarded)
                {
                    binding.validate(name, fifo, &ports, true)?;
                }
                Ok(None)
            })?;
            Ok(result)
        })
    }

    fn validate_forwarding(
        &self,
        owner: &str,
        caller: &Task,
        inputs: &BTreeMap<&str, Vec<Forwarding<'_>>>,
    ) -> Result<(), ParseError> {
        for (child, calls) in caller.call_groups() {
            let Some(task) = self.tasks.get(child).filter(|t| !t.tasks.is_empty()) else {
                continue;
            };
            for (i, call) in calls.iter().enumerate() {
                let missing = |(n, ..): &Forwarding| !call.args.contains_key(*n);
                let source = match inputs.get(child.as_str()) {
                    Some(ports) => ports.iter().copied().find(missing),
                    None => task.forwarded_names().find(missing),
                };
                if let Some((port, target, dest)) = source {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{owner}.tasks.{child}[{i}].args.{port}"),
                        message: format!(
                            "`{port}` bound to `{target}.{dest}` in `{child}` \
                             has no incoming binding"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    fn walk_hierarchy<'g, T, E: From<ParseError>, I: Iterator<Item = &'g String>>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
        edges: impl Fn(&'g Task) -> I,
        mut summarize: impl FnMut(&'g str, &'g Task, &BTreeMap<&'g str, T>) -> Result<T, E>,
    ) -> Result<BTreeMap<&'g str, T>, E> {
        let mut complete = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut roots = roots.into_iter();
        let mut active = BTreeMap::new();
        let mut path: Vec<(&str, &Task, I)> = Vec::new();
        loop {
            let name = if let Some((parent, task, children)) = path.last_mut() {
                let Some(child) = children.next() else {
                    let result = summarize(parent, task, &complete)?;
                    self.validate_forwarding(parent, task, &inputs)?;
                    complete.insert(*parent, result);
                    active.remove(*parent);
                    path.pop();
                    continue;
                };
                child.as_str()
            } else if let Some(root) = roots.next() {
                root
            } else {
                return Ok(complete);
            };
            // Invocation validation diagnoses missing definitions.
            let Some(task) = self.tasks.get(name) else {
                continue;
            };
            let done = complete.contains_key(name);
            // Only repeated calls need an index. Mark them while visiting
            // each edge. Check their bindings after checking the caller.
            if !task.tasks.is_empty()
                && path
                    .last()
                    .is_some_and(|(_, caller, ..)| done || caller.tasks[name].len() > 1)
            {
                inputs.entry(name).or_insert_with(|| {
                    let mut seen = BTreeSet::new();
                    task.forwarded_names()
                        .filter(|(n, ..)| seen.insert(*n))
                        .collect::<Vec<_>>()
                });
            }
            if done {
                continue;
            }
            if let Some(start) = active.insert(name, path.len()) {
                let parent = path.last().expect("an active task has a path").0;
                let mut cycle: Vec<_> = path[start..].iter().map(|(name, ..)| *name).collect();
                cycle.push(name);
                return Err(ParseError::Schema {
                    path: format!("tasks.{parent}.tasks.{name}"),
                    message: format!("task hierarchy contains a cycle: {}", cycle.join(" -> ")),
                }
                .into());
            }
            // Flattening and AI Engine expansion stop at leaves. Check this
            // even when a transform receives a graph built directly in memory.
            if task.level == TaskLevel::Lower {
                if let Some(child) = task.children().next() {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{name}.tasks.{child}[0]"),
                        message: format!("leaf task `{name}` cannot invoke task `{child}`"),
                    }
                    .into());
                }
            }
            path.push((name, task, edges(task)));
        }
    }
}

type Forwarding<'g> = (&'g str, &'g str, &'g str);
type ForwardedPort<'g> = (&'g str, usize, (&'g str, &'g str));

// A ring with no declared frame needs a binding for every lane. When
// there are fewer edges than lanes, an unchecked array can have enormous
// gaps. The first query handles lane zero. Stack the rest in numeric order.
fn bound_lanes(port: &Port, edges: &[ForwardedPort<'_>]) -> Option<Vec<u32>> {
    let n = port.stream_channels()?;
    if port.frame.is_some() || n as usize <= edges.len() {
        return None;
    }
    let prefix = format!("{}[", port.name);
    let start = edges.partition_point(|(name, ..)| *name < prefix.as_str());
    let mut used: Vec<_> = edges[start..]
        .iter()
        .map_while(|(name, ..)| name.strip_prefix(&prefix))
        .filter_map(|rest| crate::port::channel_index(rest.strip_suffix(']')?))
        .filter(|&i| i > 0 && i < n)
        .collect();
    used.sort_unstable_by(|a, b| b.cmp(a));
    used.dedup();
    Some(used)
}

impl<'g> PortDeclarations<'g> {
    /// Check the logical declarations available before connecting RTL pins.
    /// A partial graph can leave a port to be inferred from its module.
    /// Direct RTL callers can size a scalar at its destination register.
    ///
    /// # Errors
    /// Reports a binding that conflicts with a declared interface.
    pub fn check_connections(&self, owner: &str, task: &'g Task) -> Result<(), ParseError> {
        for binding in self.bindings(owner, task) {
            let fifo = binding.argument.name().and_then(|key| task.fifos.get(key));
            binding.validate(owner, fifo, self, false)?;
        }
        Ok(())
    }

    /// A failed lookup can still designate an array lane outside its bounds.
    /// Exact declarations, including names with brackets, take precedence.
    fn is_array(&self, task: &str, name: &str, resolved: Option<&Port>) -> bool {
        let declaration = resolved.or_else(|| {
            let (base, _, "") = crate::port::array_parts(name)? else {
                return None;
            };
            self.exact(task, base)
        });
        declaration.is_some_and(|port| port.stream_channels().is_some())
    }
}

impl Port {
    fn validate_channels(&self, task: &str, index: usize) -> Result<(), ParseError> {
        self.check_channels()
            .map_err(|(field, message)| ParseError::Schema {
                path: format!("tasks.{task}.ports[{index}].{field}"),
                message,
            })
    }

    /// AI Engine streams move whole words. An `async_mmap` bridge moves
    /// one element per AXI beat, a power of two of bytes.
    fn check_width(&self, name: &str, task: &Task) -> Result<(), String> {
        let width = self.width;
        // RTL declarations use width - 1 as their most-significant index.
        if width == 0 {
            return Err(format!(
                "port `{}` of task `{name}` has width 0; a port carries at least one bit",
                self.name
            ));
        }
        if task.synth == crate::SynthTarget::Aie
            && (self.cat.is_stream() || self.cat == ArgCategory::AsyncMmap)
        {
            self.aie_transfer_words(name).map_err(|error| error.0)?;
            return Ok(());
        }
        self.cat.check_async_mmap_width(name, &self.name, width)
    }
}

impl<'g> PortBinding<'g> {
    /// Check both ends of a binding. Only a partial RTL graph can omit
    /// declarations. A forwarded port and its FIFO can both carry information.
    fn validate(
        self,
        owner: &str,
        fifo: Option<&InterconnectDefinition>,
        ports: &PortDeclarations<'g>,
        source_graph: bool,
    ) -> Result<(), ParseError> {
        let (child, name, arg) = (self.invocation.0, self.port_name, self.argument);
        let schema = |message| ParseError::Schema {
            path: format!("tasks.{owner}.tasks.{child}.args.{name}"),
            message,
        };
        let bound = match &arg.arg {
            ArgSource::Name(name) => name,
            ArgSource::Literal(value) => {
                return self.constant_port(value, source_graph).map_err(schema)
            }
        };
        let error = |problem| schema(format!("`{bound}` is bound to `{name}`, but {problem}"));
        let kind = arg.cat.as_str();
        let shape = |p: &Port| (p.width, p.chan_count, p.chan_size);
        let problem = match (self.port, self.parent_port, fifo) {
            (None, ..) if source_graph => format!("`{child}` declares no port `{name}`"),
            (Some(port), ..) if port.stream_channels().is_some() && port.name == name => {
                format!("stream array `{child}.{name}` requires an explicit lane index")
            }
            (_, Some(parent), _)
                if parent.stream_channels().is_some()
                    && parent.name == *bound
                    && fifo.is_none_or(|f| f.depth.is_none()) =>
            {
                format!("stream array `{owner}.{bound}` requires an explicit lane index")
            }
            (Some(port), ..) if !arg.cat.matches_child_port(port.cat) => format!(
                "a `{kind}` argument cannot bind the `{}` port `{child}.{}`",
                port.cat.as_str(),
                port.name
            ),
            (_, Some(parent), _) if !arg.cat.matches_parent_port(parent.cat) => format!(
                "a `{kind}` argument cannot bind the `{}` parent port `{owner}.{bound}`",
                parent.cat.as_str()
            ),
            // Source bindings preserve the scalar's bits. The lower-level
            // RTL API also models controllers with different register widths.
            (Some(port), Some(parent), _) if port.cat.is_scalar() => {
                if !source_graph || port.width == parent.width {
                    return Ok(());
                }
                format!(
                    "the scalar port `{child}.{name}` is {} bits wide, \
                     but the parent scalar port `{owner}.{bound}` is {} bits wide",
                    port.width, parent.width
                )
            }
            (Some(port), Some(parent), _)
                if port.cat == ArgCategory::Mmap
                    && port.chan_count.is_some()
                    && shape(parent) != shape(port) =>
            {
                format!(
                    "the hmap port `{child}.{}` takes an hmap of its own \
                     shape, which `{owner}.{bound}` is not",
                    port.name
                )
            }
            (Some(port), Some(parent), _) if port.width != parent.width => {
                let kind = if port.cat.is_stream() {
                    "stream"
                } else {
                    "memory"
                };
                format!(
                    "the {kind} port `{child}.{name}` has {}-bit elements, \
                     but the parent {kind} port `{owner}.{bound}` has {}-bit elements",
                    port.width, parent.width
                )
            }
            (_, None, None) if source_graph => {
                format!("`{owner}` declares no port or FIFO `{bound}`")
            }
            (_, None, Some(_)) if !arg.cat.is_stream() => {
                format!("a `{kind}` argument cannot bind the FIFO `{owner}.{bound}`")
            }
            (_, None, Some(fifo)) if arg.cat.is_frames() && fifo.depth.is_none() => {
                return Err(ParseError::FrameChannel {
                    task: owner.to_owned(),
                    stream: bound.to_owned(),
                    problem: format!(
                        "frame port `{name}` must bind a stream the task declares or one of \
                         its stream ports"
                    ),
                });
            }
            (_, None, Some(fifo)) if fifo.depth.is_none() && ports.is_array(owner, bound, None) => {
                format!("`{owner}` declares no stream lane `{bound}`")
            }
            _ => return Ok(()),
        };
        Err(error(problem))
    }

    // A constant always names a scalar declaration exactly.
    fn constant_port(self, value: &WireValue, source_graph: bool) -> Result<(), String> {
        let (child, name, arg) = (self.invocation.0, self.port_name, self.argument);
        let kind = arg.cat.as_str();
        let problem = match self.port.filter(|p| p.name == name) {
            _ if !value.is_valid() => {
                format!("invalid constant {value}: the value must fit a width of 1..=64 bits")
            }
            _ if !arg.cat.is_scalar() => format!(
                "constant {value} bound to a `{kind}` port; only scalar ports take constants"
            ),
            None if !source_graph && self.port.is_none() => return Ok(()),
            None => format!("constant {value} has no declared child port `{child}.{name}`"),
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
            Some(_) => return Ok(()),
        };
        Err(problem)
    }
}

impl Task {
    /// Before validation keep the first binding per child in definition order.
    fn forwarded_ports(&self) -> Vec<ForwardedPort<'_>> {
        let named = || {
            self.arguments()
                .filter_map(|((child, ..), port, arg)| Some((arg.name()?, child, port)))
        };
        let mut links = Vec::with_capacity(named().count());
        for (index, (source, child, port)) in named().enumerate() {
            links.push((source, index, (child, port)));
        }
        links.sort_unstable();
        links.dedup_by(|(s, _, (c, _)), (t, _, (d, _))| s == t && c == d);
        links
    }

    /// A nested call must supply every name its body forwards. A local
    /// queue owns its stream bindings, and unused lanes need no binding.
    fn forwarded_names(&self) -> impl Iterator<Item = Forwarding<'_>> {
        self.arguments().filter_map(|((child, ..), port, arg)| {
            let name = arg.name()?;
            let local =
                arg.cat.is_stream() && self.fifos.get(name).is_some_and(|f| f.depth.is_some());
            (!local).then_some((name, child, port))
        })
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
        let mut frames: BTreeMap<_, u32> = BTreeMap::new();
        let child_frames = |child: &str| {
            children.get(child).ok_or_else(|| ParseError::Schema {
                path: format!("tasks.{task}.tasks.{child}"),
                message: format!("task `{task}` invokes undeclared task `{child}`"),
            })
        };
        self.check_streams(task, |raw, fifo| {
            let binding = ports.binding(task, raw);
            let child = binding.invocation.0;
            let name = binding.port_name;
            let source = binding.argument.name();
            let frame = match source {
                Some(_) => child_frames(child)?.get(name).copied(),
                None => None,
            };
            binding.validate(task, fifo, ports, true)?;
            let (Some(stream), Some(port)) = (source, binding.port) else {
                return Ok(None);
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
            Ok(Some((port.width, frame)))
        })?;
        // Include zero-argument calls and empty instance groups.
        for child in self.tasks.keys() {
            child_frames(child)?;
        }
        Ok(frames)
    }

    /// Both graph loading and physical walks check the actual calls against the
    /// declared ends. Loading also resolves widths and forwarded frame sizes.
    fn check_streams<'g>(
        &'g self,
        task: &str,
        mut inspect: impl FnMut(
            (Invocation<'g>, &'g str, &'g Arg),
            Option<&'g InterconnectDefinition>,
        ) -> Result<Option<(u32, Option<u32>)>, ParseError>,
    ) -> Result<(), ParseError> {
        if self.tasks.is_empty() && self.fifos.is_empty() {
            return Ok(());
        }
        let mut streams = HashMap::with_capacity(self.fifos.len());
        let mut missing = None;
        for raw @ ((child, index, _), name, argument) in self.arguments() {
            let fifo = argument.name().and_then(|key| self.fifos.get(key));
            let shape = inspect(raw, fifo)?;
            let Some((stream, role)) = argument.stream_endpoint() else {
                continue;
            };
            let (producer, consumer) = streams.entry(stream).or_insert((None, None));
            if role
                .select(&mut *producer, &mut *consumer)
                .replace(shape)
                .is_some()
            {
                let action = role.select("produced", "consumed");
                return Err(ParseError::Schema {
                    path: format!("tasks.{task}.tasks.{child}[{index}].args.{name}"),
                    message: format!(
                        "stream `{stream}` of task `{task}` is {action} more than once"
                    ),
                });
            }
            if let (Some((p, written)), Some((c, read))) = (producer.flatten(), consumer.flatten())
            {
                if p != c && fifo.is_some_and(|f| f.depth.is_some()) {
                    let (first, second) = role.select((c, p), (p, c));
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task}.fifos.{stream}"),
                        message: format!(
                            "stream `{stream}` of task `{task}` binds both {first}-bit and \
                             {second}-bit child ports; every endpoint of a stream has one element width"
                        ),
                    });
                }
                if let (Some(a), Some(b)) = (written, read) {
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
            let Some(fifo) = fifo else { continue };
            let field = role.select("produced_by", "consumed_by");
            let error = |message| ParseError::Schema {
                path: format!("tasks.{task}.fifos.{stream}.{field}"),
                message,
            };
            match fifo.endpoint(role) {
                Some(end) if !end.matches(child, index) => {
                    return Err(error(format!(
                        "stream `{stream}` names `{}[{}]` as its endpoint, but is bound \
                     to `{child}[{index}].{name}`",
                        end.0, end.1
                    )))
                }
                None if fifo.depth.is_some() => {
                    // A missing reference cannot hide a disagreement between actual frames.
                    missing.get_or_insert_with(|| {
                        error(format!(
                            "internal stream `{stream}` is bound to `{child}[{index}].{name}` \
                         but lacks `{field}`"
                        ))
                    });
                }
                _ => {}
            }
        }
        if let Some(error) = missing {
            return Err(error);
        }
        for (name, fifo) in &self.fifos {
            let (producer, consumer) = streams.get(name.as_str()).copied().unwrap_or_default();
            for (field, end, present) in [
                ("produced_by", &fifo.produced_by, producer),
                ("consumed_by", &fifo.consumed_by, consumer),
            ] {
                if let Some(end) = end.as_ref().filter(|_| present.is_none()) {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task}.fifos.{name}.{field}"),
                        message: format!(
                            "stream `{name}` names `{}[{}]` as `{field}` but has no matching port binding",
                            end.0, end.1
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::fixtures::{self, arg, fifo, hls, stream, typed_port};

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
        typed_port(cat, name, "int", 32)
    }

    fn framed(name: &str, cat: &str, frame: u32) -> Value {
        let mut port = port(name, cat);
        port["frame"] = json!(frame);
        port
    }

    #[test]
    fn graph_version_is_checked_before_the_task_hierarchy() {
        let mut doc = hls("T", json!({"T": {"level": "lower", "srcs": []}}));
        doc["schema_version"] = json!(4);
        assert_eq!(parse(&doc).unwrap().schema_version, SCHEMA_VERSION);

        // A pre-versioning graph spells constants like wire names.
        doc["tasks"] = json!({});
        doc.as_object_mut().unwrap().remove("schema_version");
        let old = parse(&doc).expect_err("pre-versioning graph");
        assert!(
            matches!(old, ParseError::OutdatedSchemaVersion { found: 1, .. }),
            "{old}"
        );
        assert!(old.to_string().contains("regenerate"), "{old}");

        doc["schema_version"] = json!(999);
        let new = parse(&doc).expect_err("future graph").to_string();
        assert!(new.contains("999") && new.contains("regenerate"), "{new}");
    }

    fn constant_graph(ctype: &str, width: u32, value: u64) -> Value {
        hls(
            "T",
            json!({
                "T": {"level": "upper", "tasks": {"A": [{"args": {
                    "n": {"arg": {"width": width, "value": value}, "cat": "scalar"}
                }}]}},
                "A": {"level": "lower", "ports": [typed_port("scalar", "n", ctype, width)]}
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

        for ports in [json!([]), json!([port("other", "scalar")])] {
            let mut missing = valid.clone();
            missing["tasks"]["A"]["ports"] = ports;
            reject(&missing, path, "no declared child port");
        }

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
    fn declared_top_must_name_a_task() {
        reject(&hls("T", json!({})), "top", "top task `T` is not declared");
    }

    #[test]
    fn zero_argument_invokes_keep_their_name_and_require_a_definition() {
        let mut graph = hls(
            "Top",
            json!({
                "Leaf": {"level": "lower", "ports": [], "tasks": {}, "fifos": {}},
                "Top": {"level": "upper", "ports": [], "fifos": {},
                    "tasks": {"Leaf": [{"name": "reader", "args": {}, "step": 0}]}}
            }),
        );
        let parsed = parse(&graph).expect("named call");
        assert_eq!(
            parsed.tasks["Top"].tasks["Leaf"][0].name.as_deref(),
            Some("reader")
        );
        graph["tasks"]["Top"]["tasks"]["Leaf"] = json!([{"args": {}}]);
        graph["tasks"].as_object_mut().unwrap().remove("Leaf");
        reject(
            &graph,
            "tasks.Top.tasks.Leaf",
            "task `Top` invokes undeclared task `Leaf`",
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
        let mut graph = hls("T", json!({"T": {"level": "upper"}}));
        graph.as_object_mut().unwrap().remove("target");
        let err = parse(&graph).expect_err("missing root target");
        assert!(err.to_string().contains("target"), "{err}");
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
                    }, "fifos": {"q": fifo(depth, ("Mid", 0), ("Sink", 0))}},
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
        for name in ["fifo", "relay_station", "axi_crossbar"] {
            let message = parse(&graph(name)).expect_err(name).to_string();
            assert!(message.contains(&format!("module `{name}`")), "{message}");
        }
        for name in [
            "fifos",
            "axi_crossbar_2",
            "axi_crossbar_axb",
            "axi_crossbar_2x1",
        ] {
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
        parse(&graph("in[0]", "s", "istream", Some(1))).expect("one indexed channel");
        reject(
            &graph("in[0]", "s", "istream", None),
            "tasks.Child.ports[1].chan_count",
            "stream array `in`",
        );
        let invalid = |port: &str, bound: &str, cat: &str, problem: &str| {
            reject(
                &graph(port, bound, cat, Some(2)),
                &format!("tasks.T.tasks.Child.args.{port}"),
                problem,
            );
        };
        for (port, cat) in [
            ("in[00]", "istream"),
            ("in[2]", "istream"),
            ("in[bad]", "istream"),
            ("m", "scalar"),
        ] {
            let problem = format!("`Child` declares no port `{port}`");
            invalid(port, "s", cat, &problem);
        }

        let mismatch = |port, bound, cat, target: &str| {
            let problem = format!("a `{cat}` argument cannot bind {target}");
            invalid(port, bound, cat, &problem);
        };
        mismatch("n", "s", "istream", "the `scalar` port `Child.n`");
        invalid(
            "in[0]",
            "missing",
            "istream",
            "`T` declares no port or FIFO `missing`",
        );
        let parent = "the `istream` parent port `T.s`";
        mismatch("n", "s", "scalar", parent);
        mismatch("n", "q", "scalar", "the FIFO `T.q`");
        mismatch("out", "s", "ostream", parent);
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
                            "q": fifo(4, ("Producer", 0), ("Sink", 0))
                        }},
                    "FrameSink": {"level": "lower", "ports": [framed("in", "iframes", 4)]},
                    "Producer": {"level": "lower", "ports": [port("out", "ostream")]},
                    "Sink": {"level": "lower", "ports": [port("in", "istream")]}
                }),
            )
        };
        parse(&graph()).expect("matching stream widths");

        let mut sparse = graph();
        sparse["tasks"]["Top"]["fifos"]["arrays[0]"] = json!({});
        sparse["tasks"]["Top"]["fifos"]["q"]["produced_by"] = Value::Null;
        reject(
            &sparse,
            "tasks.Top.fifos.q.produced_by",
            "bound to `Producer[0].out` but lacks `produced_by`",
        );
        sparse["tasks"]["Top"]["tasks"]["Producer"] = json!([]);
        parse(&sparse).expect("an external port and an unbound direction need no reference");
        // A real call to Producer without a binding cannot supply q, either.
        sparse["tasks"]["Top"]["tasks"]["Producer"] = json!([{"args": {}}]);
        sparse["tasks"]["Top"]["fifos"]["q"]["produced_by"] = json!(["Producer", 0]);
        reject(
            &sparse,
            "tasks.Top.fifos.q.produced_by",
            "no matching port binding",
        );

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
        // A depthless FIFO forwards a declaration. It cannot add a lane.
        alias["tasks"]["Top"]["fifos"]["arrays[00]"] = json!({"consumed_by": ["Sink", 0]});
        reject(
            &alias,
            "tasks.Top.tasks.Sink.args.in",
            "declares no stream lane `arrays[00]`",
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
        let mmap = |name: &str| typed_port("mmap", name, "int*", 32);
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

        // A parent count and a child size cannot combine into a new hmap.
        let mut split = graph("h", 1024);
        split["tasks"]["T"]["ports"][2]["chan_size"] = Value::Null;
        split["tasks"]["Mid"]["ports"][2]["chan_count"] = Value::Null;
        reject(
            &split,
            "tasks.Mid.ports[2].chan_count",
            "both chan_count and chan_size",
        );
        split["tasks"]["Mid"]["ports"][2] = mmap("g");
        reject(
            &split,
            "tasks.T.ports[2].chan_size",
            "both chan_count and chan_size",
        );
        let mut mismatch = graph("h", 1024);
        mismatch["tasks"]["T"]["ports"][0]["width"] = json!(64);
        for cat in ["mmap", "async_mmap"] {
            mismatch["tasks"]["Mid"]["ports"][0]["cat"] = json!(cat);
            mismatch["tasks"]["T"]["tasks"]["Mid"][0]["args"]["m[0]"]["cat"] = json!(cat);
            reject(
                &mismatch,
                "tasks.T.tasks.Mid.args.m[0]",
                "parent memory port `T.a[0]` has 64-bit elements",
            );
        }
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
        let mut doc = hls(
            "T",
            json!({"T": {"level": "lower", "ports": [port("n", "scalar")]}}),
        );
        doc["tasks"]["T"]["ports"][0]["width"] = json!(0);
        reject(
            &doc,
            "tasks.T.ports[0].width",
            "port `n` of task `T` has width 0",
        );
        doc["tasks"]["T"]["ports"][0]["width"] = json!(1);
        parse(&doc).expect("a one-bit port");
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

    /// T streams q from Src to Dst. Derive both argument categories
    /// from the declarations, including frame views on either side.
    fn stream_pair(out: &Value, input: &Value, synth: &str) -> Value {
        let bound = |p: &Value| json!({(p["name"].as_str().unwrap()): {"arg":"q","cat":p["cat"]}});
        json!({
            "T": {"level": "upper", "tasks": {
                "Src": [{"args": bound(out)}],
                "Dst": [{"args": bound(input)}]
            }, "fifos": {"q": fifo(16, ("Src", 0), ("Dst", 0))}},
            "Src": {"level": "lower", "ports": [out]},
            "Dst": {"level": "lower", "synth": synth, "ports": [input]}
        })
    }

    fn frame_channel(graph: &TaskGraph) -> Option<FrameChannel> {
        let ports = PortDeclarations::of_tasks(&graph.tasks);
        ports.fifo_bindings(graph, &graph.top, &graph.tasks[&graph.top])["q"].frame
    }

    #[test]
    fn a_stream_of_depth_zero_is_rejected() {
        let mut graph = hls(
            "T",
            stream_pair(&port("s", "ostream"), &port("s", "istream"), "hls"),
        );
        graph["tasks"]["T"]["ports"] = json!([port("s", "scalar")]);
        graph["tasks"]["T"]["fifos"]["q"]["depth"] = json!(0);
        reject(&graph, "tasks.T.fifos.q.depth", "depth 0");
        graph["tasks"]["T"]["fifos"]["q"]["depth"] = json!(1);
        parse(&graph).expect("a stream of depth 1");
    }

    #[test]
    fn a_frame_size_belongs_to_a_leaf_and_is_required_for_frame_views() {
        let graph = |frame: u32| {
            let mut tasks =
                stream_pair(&framed("o", "oframes", frame), &port("i", "istream"), "hls");
            tasks["T"]["fifos"]["q"]["depth"] = json!(2);
            hls("T", tasks)
        };
        let field = "tasks.Src.ports[0].frame";
        reject(&graph(0), field, "moves frames of 0 elements");
        let mut missing = graph(2);
        missing["tasks"]["Src"]["ports"][0]["frame"] = Value::Null;
        reject(&missing, field, "has no frame size");
        for (level, cat) in [
            ("upper", "oframes"),
            ("upper", "ostream"),
            ("lower", "ostreams"),
            ("lower", "scalar"),
            ("lower", "mmap"),
        ] {
            let mut misplaced = graph(2);
            misplaced["tasks"]["Src"]["level"] = json!(level);
            let port = &mut misplaced["tasks"]["Src"]["ports"][0];
            port["cat"] = json!(cat);
            if cat == "ostreams" {
                port["chan_count"] = json!(1);
            }
            reject(&misplaced, field, "only a leaf's frame port");
        }
        let graph = parse(&graph(2)).expect("a frame of 2");
        let channel = frame_channel(&graph).expect("a channel");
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
    fn an_async_mmap_element_fills_one_axi_beat() {
        // A zero-count invoke leaves the child definition in the graph,
        // even when the partition will never build its movers.
        let graph = |width: u32| {
            hls(
                "Top",
                json!({
                    "Top": {"level": "upper"},
                    "L": {"level": "lower", "ports": [typed_port("async_mmap", "mem", "Elem", width)]}
                }),
            )
        };
        let path = "tasks.L.ports[0].width";
        for (width, padded) in [(96, 128), (24, 32), (1, 8)] {
            reject(
                &graph(width),
                path,
                &format!("pad the element type to {padded} bits"),
            );
        }
        for width in [1025, 2048, u32::MAX] {
            reject(&graph(width), path, "split the element into smaller values");
        }
        for width in [8, 16, 32, 64, 128, 256, 512, 1024] {
            let mut doc = graph(width);
            parse(&doc).expect("one AXI beat");
            doc["tasks"]["L"]["synth"] = json!("aie");
            if width < 32 {
                reject(&doc, path, "power-of-two width from 32 to 1024 bits");
            } else {
                parse(&doc).expect("one AXI beat of whole AI Engine words");
            }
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
                    }}]}, "fifos": {"q": fifo(16, ("Feedback", 0), ("Feedback", 0))}},
                    "Feedback": {"level": "lower", "ports": [
                        {"name": "in", "cat": input, "type": "int", "width": 32, "frame": frame},
                        framed("out", "oframes", 8)]}
                }),
            )
        };
        let mixed = parse(&graph(ArgCategory::Istream, None)).expect("feedback");
        assert_eq!(
            frame_channel(&mixed),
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
                    stream("istream", "in", 32),
                    stream("ostream", "out", 32)]},
                "Turn": {"level": "lower", "ports": [
                    {"cat": "istream", "name": "in", "type": "float", "width": 32, "frame": 64},
                    {"cat": "ostream", "name": "out", "type": "float", "width": 32, "frame": 64}]}
            }),
        );
        let graph = parse(&graph).expect("graph");
        assert_eq!(
            fixtures::ring_shapes(&graph.rings()),
            [("rows", true, 64, 4), ("cols", false, 64, 8)]
        );
    }

    #[test]
    fn a_frame_port_reaches_a_frame_channel_whose_ends_agree_on_the_frame() {
        let check = |tasks| parse(&hls("T", tasks));
        let rejects = |tasks, needle: &str| {
            let message = check(tasks).expect_err("rejected").to_string();
            assert!(message.contains(needle), "{message}");
        };
        let writer = framed("out", "oframes", 8);
        let reader = framed("in", "iframes", 8);
        check(stream_pair(&writer, &port("in", "istream"), "hls")).expect("view to stream");
        check(stream_pair(&port("out", "ostream"), &reader, "aie")).expect("PLIO into an AIE view");
        rejects(
            stream_pair(&writer, &framed("in", "iframes", 4), "hls"),
            "stream `q` of task `T` cannot be a frame channel: its producer moves frames of 8 \
             elements and its consumer frames of 4",
        );
        // Missing metadata cannot hide an incompatible frame. An
        // explicit endpoint must identify the instance that binds it.
        let mut partial = stream_pair(&writer, &reader, "hls");
        partial["T"]["fifos"]["q"]["consumed_by"] = Value::Null;
        reject(
            &hls("T", partial.clone()),
            "tasks.T.fifos.q.consumed_by",
            "bound to `Dst[0].in` but lacks `consumed_by`",
        );
        partial["Dst"]["ports"][0]["frame"] = json!(4);
        rejects(partial, "consumer frames of 4");
        let mut stale = stream_pair(&writer, &reader, "hls");
        stale["T"]["fifos"]["q"]["produced_by"] = json!(["Src", 1]);
        reject(
            &hls("T", stale),
            "tasks.T.fifos.q.produced_by",
            "bound to `Src[0].out`",
        );

        // A PL frame port at a PLIO gets its channel in the PL kernel's top.
        check(stream_pair(&writer, &port("in", "istream"), "aie")).expect("PL view into a PLIO");

        // `Dst` hands its own port to `View`, or a stream it never declares.
        let through = |stream: &str| {
            let mut tasks = stream_pair(&port("out", "ostream"), &port("in", "istream"), "hls");
            tasks["Dst"]["level"] = json!("upper");
            tasks["Dst"]["tasks"] = json!({"View": [{"args": {"in": arg(stream, "iframes")}}]});
            tasks["View"] = json!({"level": "lower", "ports": [reader]});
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
            json!({"T": {"level": "lower", "ports": [reader]}}),
            "a top task's frame port has no task to hold its frame channel",
        );
    }
}
