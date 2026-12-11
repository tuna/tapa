//! Root task-graph container.
//!
//! `TaskGraph` is the single root type for both the `tapacc` output and the
//! post-synthesis design model; it is persisted inside the work dir's
//! `tapa.json`, which `tapa pack` copies verbatim into the `.zip` archive for
//! `frt-cosim` to read back.
//! Field declaration order is stable so serializing re-emits keys
//! deterministically; `tasks` uses [`BTreeMap`] so keys come out
//! alphabetically, matching the sorted order `tapa analyze` writes.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::ParseError;
use crate::interconnect::EndpointRole;
use crate::port::ArgCategory;
use crate::target::Target;
use crate::task::Task;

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
    /// task named after a [support module](SUPPORT_MODULES), an invocation of
    /// an undeclared task, a cycle in the task hierarchy, an invalid
    /// invoke-site constant, an argument bound to a port its child lacks or to
    /// an incompatible parent-scope port/FIFO, stream endpoints of different
    /// element widths, a zero-width port, a stream of depth 0, a misplaced
    /// ring or one whose slot count is not a nonzero power of two, an
    /// `async_mmap` element that is not a power of two of at least 8 bits, or
    /// a stream shallower than a frame it carries.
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
        if !self.tasks.contains_key(&self.top) {
            return Err(ParseError::Schema {
                path: "top".to_string(),
                message: format!("top task `{}` is not declared in `tasks`", self.top),
            });
        }
        self.validate_task_names()?;
        self.validate_port_widths()?;
        self.validate_literals()?;
        self.validate_invocations()?;
        let frames = self.summarize_hierarchy(Task::port_frames)?;
        self.validate_stream_depths()?;
        self.validate_frame_sizes()?;
        self.validate_rings()?;
        self.validate_async_mmap_widths()?;
        self.validate_frame_depths(&frames)?;
        self.validate_frame_channels(&frames)
    }

    /// No task takes the name of a module TAPA ships with the design: one
    /// of the two would replace the other in the generated RTL.
    fn validate_task_names(&self) -> Result<(), ParseError> {
        match self.tasks.keys().find(|name| is_support_module(name)) {
            Some(name) => Err(ParseError::Schema {
                path: format!("tasks.{name}"),
                message: format!(
                    "task `{name}` has the name of the Verilog module `{name}` that TAPA \
                     ships with the generated RTL; rename the task"
                ),
            }),
            None => Ok(()),
        }
    }

    /// Every port carries at least one bit. RTL declarations use `width - 1`
    /// as their most-significant index, so accepting zero here would either
    /// underflow during codegen or silently turn a zero-width scalar into one
    /// bit, depending on which projection sees it first.
    fn validate_port_widths(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            if let Some(index) = task.ports.iter().position(|port| port.width == 0) {
                return Err(ParseError::Schema {
                    path: format!("tasks.{task_name}.ports[{index}].width"),
                    message: format!(
                        "port `{}` of task `{task_name}` has width 0; a port carries at least one bit",
                        task.ports[index].name
                    ),
                });
            }
        }
        Ok(())
    }

    /// A frame holds at least one element; the frame channel's bank count
    /// and its memory port's width divide by and count down from the size.
    fn validate_frame_sizes(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            if let Some(index) = task.ports.iter().position(|port| port.frame == Some(0)) {
                return Err(ParseError::Schema {
                    path: format!("tasks.{task_name}.ports[{index}].frame"),
                    message: format!(
                        "port `{}` of task `{task_name}` moves frames of 0 elements; a frame \
                         holds at least one",
                        task.ports[index].name
                    ),
                });
            }
        }
        Ok(())
    }

    /// A ring belongs only to a Vitis graph and a single stream port of the
    /// upper top that reaches a frame port. Its slot count is a nonzero power
    /// of two: both sides count frames modulo 2^32, but the host selects
    /// `count % slots` while the RTL advances through slots in order, so only
    /// a power of two keeps them in step when the counter wraps.
    fn validate_rings(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            for (index, port) in task.ports.iter().enumerate() {
                let Some(slots) = port.ring else {
                    continue;
                };
                if self.target != Target::XilinxVitis {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.ports[{index}].ring"),
                        message: format!(
                            "ring port `{}` of task `{task_name}` appears in target `{}`; rings \
                             exist only in `xilinx-vitis` graphs",
                            port.name,
                            self.target.as_str()
                        ),
                    });
                }
                let is_top_frame_stream = task_name == &self.top
                    && task.level == crate::task::TaskLevel::Upper
                    && matches!(port.cat, ArgCategory::Istream | ArgCategory::Ostream)
                    && self.reached_frame(task_name, &port.name, true).is_some();
                if !is_top_frame_stream {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.ports[{index}].ring"),
                        message: format!(
                            "ring annotation on port `{}` of task `{task_name}`; only a stream \
                             port of the upper top task `{}` that reaches a frame port has a ring",
                            port.name, self.top
                        ),
                    });
                }
                if !slots.is_power_of_two() {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.ports[{index}].ring"),
                        message: format!(
                            "ring port `{}` of task `{task_name}` has {slots} slots; a ring holds \
                             a nonzero power-of-two number of frames",
                            port.name
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// An `async_mmap` element is a power of two of at least 8 bits: its
    /// bridge moves one element per AXI beat, and an AXI beat is a power of
    /// two of bytes.
    fn validate_async_mmap_widths(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            for (index, port) in task.ports.iter().enumerate() {
                let width = port.width;
                if port.cat != ArgCategory::AsyncMmap || (width >= 8 && width.is_power_of_two()) {
                    continue;
                }
                let guidance = width.max(8).checked_next_power_of_two().map_or_else(
                    || "use a power-of-two width representable in 32 bits".to_string(),
                    |padded| format!("pad the element type to {padded} bits"),
                );
                return Err(ParseError::Schema {
                    path: format!("tasks.{task_name}.ports[{index}].width"),
                    message: format!(
                        "async_mmap port `{}` of task `{task_name}` has {width}-bit elements; \
                         an async_mmap element is a power of two of at least 8 bits; {guidance}",
                        port.name
                    ),
                });
            }
        }
        Ok(())
    }

    /// A stream a task declares holds at least one element. With a depth of
    /// 0 its writer could never write, yet software simulation runs it
    /// anyway and its RTL FIFO never fills, overwriting what it holds.
    fn validate_stream_depths(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            for (stream, fifo) in &task.fifos {
                if fifo.depth == Some(0) {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.fifos.{stream}.depth"),
                        message: format!(
                            "stream `{stream}` of task `{task_name}` has depth 0; a \
                             stream holds at least one element"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Both ends of a stream agree on the frame where both move frames, and a
    /// frame port's stream reaches a frame channel: one its invoker declares,
    /// or one of the invoker's stream ports, which the channel is behind. A
    /// leaf top has no invoker to hold the channel.
    fn validate_frame_channels(&self, frames: &PortFrames<'_>) -> Result<(), ParseError> {
        let top = &self.tasks[&self.top];
        if let Some(port) = top.ports.iter().find(|port| port.cat.is_frames()) {
            return Err(ParseError::FrameChannel {
                task: self.top.clone(),
                stream: port.name.clone(),
                problem: "a top task's frame port has no task to hold its frame \
                          channel; invoke the leaf from an upper top task"
                    .to_string(),
            });
        }
        for (task_name, task) in &self.tasks {
            let error = |stream: &str, problem: String| ParseError::FrameChannel {
                task: task_name.clone(),
                stream: stream.to_string(),
                problem,
            };
            for (_, port, arg) in task.arguments().filter(|(_, _, arg)| arg.cat.is_frames()) {
                let Some(stream) = arg.name() else {
                    continue;
                };
                let declared = task
                    .fifos
                    .get(stream)
                    .is_some_and(|fifo| fifo.depth.is_some());
                let passed_on = task.port(stream).is_some_and(|p| p.cat.is_stream());
                if !declared && !passed_on {
                    return Err(error(
                        stream,
                        format!(
                            "frame port `{port}` must bind a stream the task declares or one of \
                             its stream ports"
                        ),
                    ));
                }
            }
            for stream in task.fifos.keys() {
                let ends = [EndpointRole::Producer, EndpointRole::Consumer].map(|role| {
                    let end = self.fifo_endpoint(task, stream, role)?;
                    frames
                        .get(end.reference.0.as_str())?
                        .get(end.binding?.port_name)
                });
                if let [Some(a), Some(b)] = ends {
                    if a != b {
                        return Err(error(
                            stream,
                            format!(
                                "its producer moves frames of {a} elements and its \
                                 consumer frames of {b}"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// The frame size of the port `port` of `task` when the port moves
    /// frames by view: a leaf's `iframes` / `oframes`, or an upper task's
    /// stream port bound to one below it, which then carries the view's
    /// signals through the upper task.
    #[must_use]
    pub fn view_frame(&self, task: &str, port: &str) -> Option<u32> {
        self.reached_frame(task, port, false)
    }

    /// [`Self::view_frame`], or with `leaf_streams` also the frame of a
    /// leaf's `[[tapa::frame(N)]]` stream port, on the PL or the AI Engine,
    /// which a ring moves whole as it does a view's.
    fn reached_frame(&self, task: &str, port: &str, leaf_streams: bool) -> Option<u32> {
        let mut pending = vec![(task, port)];
        let mut visited = BTreeSet::new();
        while let Some((task, port)) = pending.pop() {
            let Some(def) = self.tasks.get(task) else {
                continue;
            };
            let Some(own) = def.port(port) else {
                continue;
            };
            let leaf = def.level == crate::task::TaskLevel::Lower;
            if own.cat.is_frames() || (leaf_streams && leaf) {
                if own.frame.is_some() {
                    return own.frame;
                }
            } else if !leaf
                && matches!(own.cat, ArgCategory::Istream | ArgCategory::Ostream)
                && visited.insert((task, port))
            {
                // Preserve definition order and the first binding in each.
                pending.extend(def.tasks.iter().rev().filter_map(|(child, instances)| {
                    let (name, _) = instances
                        .iter()
                        .flat_map(|instance| &instance.args)
                        .find(|(_, arg)| arg.name() == Some(port))?;
                    Some((child.as_str(), name.as_str()))
                }));
            }
        }
        None
    }

    /// The frame channel the stream `fifo_name` of `task` becomes on the PL,
    /// or `None` for a FIFO: a stream with an end that moves frames by view
    /// (see [`Self::view_frame`]). Graph validation has checked that the
    /// ends' frames agree.
    #[must_use]
    pub fn frame_channel(&self, task: &Task, fifo_name: &str) -> Option<FrameChannel> {
        let fifo = task.fifos.get(fifo_name)?;
        let view = |end| {
            let end = self.fifo_endpoint(task, fifo_name, end)?;
            self.view_frame(&end.reference.0, end.binding?.port_name)
        };
        let producer = view(EndpointRole::Producer);
        let consumer = view(EndpointRole::Consumer);
        let frame = producer.or(consumer)?;
        Some(FrameChannel {
            frame,
            // A stream the task takes rather than declares has no depth.
            banks: (fifo.depth.unwrap_or(0) / frame).max(2),
            producer_view: producer.is_some(),
            consumer_view: consumer.is_some(),
        })
    }

    /// The top's stream arguments a device-memory ring carries (see
    /// [`Ring`]), in port order.
    #[must_use]
    pub fn rings(&self) -> Vec<Ring> {
        let Some(top) = self.tasks.get(&self.top) else {
            return Vec::new();
        };
        top.ports
            .iter()
            .filter_map(|port| {
                let slots = port.ring?;
                Some(Ring {
                    port: port.name.clone(),
                    input: port.cat == ArgCategory::Istream,
                    // A PL-less top's argument reaches the AI Engine graph,
                    // whose PL projection records the frame.
                    frame: self
                        .reached_frame(&self.top, &port.name, true)
                        .or(port.frame)?,
                    slots,
                })
            })
            .collect()
    }

    /// A stream that carries `[[tapa::frame(N)]]` frames holds at least one
    /// whole frame, on every target: the AI Engine fills a frame before its
    /// reader sees any of it, so a shallower channel on PL or in software
    /// simulation could deadlock a design the AI Engine runs.
    fn validate_frame_depths(&self, frames: &PortFrames<'_>) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            for (child, port, arg) in task.arguments() {
                let (Some(&frame), Some(stream)) = (frames[child].get(port), arg.name()) else {
                    continue;
                };
                let Some(depth) = task.fifos.get(stream).and_then(|fifo| fifo.depth) else {
                    continue;
                };
                if depth < frame {
                    return Err(ParseError::FrameDepth {
                        task: task_name.clone(),
                        stream: stream.to_string(),
                        depth,
                        port: format!("{child}.{port}"),
                        frame,
                    });
                }
            }
        }
        Ok(())
    }

    /// Every invocation names a declared child task. Every argument it binds
    /// by name binds a port the child declares and a compatible port or FIFO
    /// in the parent. Codegen would otherwise index a missing child, connect a
    /// port the child's RTL lacks, or connect a parent wire that does not
    /// exist. Stream ports preserve their direction and element width,
    /// including arrays and frame views; only streams bind FIFOs, and all
    /// endpoints of one local FIFO have the same element width. An `mmap`
    /// promotes to an `async_mmap`, but not the reverse. An upper task's hmap
    /// port takes the parent's hmap of the same shape, whose channels it
    /// shares.
    fn validate_invocations(&self) -> Result<(), ParseError> {
        let binds = |arg: ArgCategory, port: ArgCategory| {
            arg == port
                || matches!(
                    (arg, port),
                    (ArgCategory::Istream, ArgCategory::Istreams)
                        | (ArgCategory::Ostream, ArgCategory::Ostreams)
                )
        };
        let binds_parent_port = |arg: ArgCategory, port: ArgCategory| {
            (arg.is_input_stream() && port.is_input_stream())
                || (arg.is_output_stream() && port.is_output_stream())
                || (arg == ArgCategory::Scalar && port == ArgCategory::Scalar)
                || (arg == ArgCategory::Mmap && port == ArgCategory::Mmap)
                || (arg == ArgCategory::AsyncMmap && port.is_mmap_like())
        };
        for (task_name, task) in &self.tasks {
            for (child_name, instances) in &task.tasks {
                let child = self
                    .tasks
                    .get(child_name)
                    .ok_or_else(|| ParseError::Schema {
                        path: format!("tasks.{task_name}.tasks.{child_name}"),
                        message: format!(
                            "task `{task_name}` invokes undeclared task `{child_name}`"
                        ),
                    })?;
                for (port_name, arg) in instances.iter().flat_map(|instance| &instance.args) {
                    let Some(bound) = arg.name() else {
                        continue;
                    };
                    let parent_port = task.port(bound);
                    let parent_fifo = task.fifos.contains_key(bound);
                    let problem = match child.port(port_name) {
                        None => format!("`{child_name}` declares no port `{port_name}`"),
                        Some(port) if !binds(arg.cat, port.cat) => format!(
                            "a `{}` argument cannot bind the `{}` port `{child_name}.{}`",
                            arg.cat.as_str(),
                            port.cat.as_str(),
                            port.name
                        ),
                        Some(port) => match parent_port {
                            Some(parent) if !binds_parent_port(arg.cat, parent.cat) => format!(
                                "a `{}` argument cannot bind the `{}` parent port \
                                 `{task_name}.{bound}`",
                                arg.cat.as_str(),
                                parent.cat.as_str()
                            ),
                            Some(parent)
                                if port.cat.is_stream()
                                    && parent.cat.is_stream()
                                    && port.width != parent.width =>
                            {
                                format!(
                                    "the stream port `{child_name}.{port_name}` has {}-bit \
                                     elements, but the parent stream port `{task_name}.{bound}` \
                                     has {}-bit elements",
                                    port.width, parent.width
                                )
                            }
                            Some(parent)
                                if port.cat == ArgCategory::Mmap
                                    && port.chan_count.is_some()
                                    && (parent.width, parent.chan_count, parent.chan_size)
                                        != (port.width, port.chan_count, port.chan_size) =>
                            {
                                format!(
                                    "the hmap port `{child_name}.{}` takes an hmap of its own \
                                 shape, which `{task_name}.{bound}` is not",
                                    port.name
                                )
                            }
                            None if !parent_fifo => {
                                format!("`{task_name}` declares no port or FIFO `{bound}`")
                            }
                            None if !arg.cat.is_stream() => format!(
                                "a `{}` argument cannot bind the FIFO `{task_name}.{bound}`",
                                arg.cat.as_str()
                            ),
                            Some(_) | None => continue,
                        },
                    };
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.tasks.{child_name}.args.{port_name}"),
                        message: format!("`{bound}` is bound to `{port_name}`, but {problem}"),
                    });
                }
            }

            self.validate_local_fifo_widths(task_name, task)?;
        }
        Ok(())
    }

    /// Every child port bound to one locally declared FIFO has the same
    /// element width. Use the bindings themselves: endpoint metadata is a
    /// projection of those bindings, not an authority for their shape.
    fn validate_local_fifo_widths(&self, task_name: &str, task: &Task) -> Result<(), ParseError> {
        let mut widths = BTreeMap::new();
        for binding in self.bindings(task) {
            let (Some(stream), Some(port)) = (binding.argument.name(), binding.port) else {
                continue;
            };
            if task
                .fifos
                .get(stream)
                .is_none_or(|fifo| fifo.depth.is_none())
            {
                continue;
            }
            if let Some(&width) = widths.get(stream) {
                if width != port.width {
                    return Err(ParseError::Schema {
                        path: format!("tasks.{task_name}.fifos.{stream}"),
                        message: format!(
                            "stream `{stream}` of task `{task_name}` binds both {width}-bit and \
                             {}-bit child ports; every endpoint of a stream has one element width",
                            port.width
                        ),
                    });
                }
            } else {
                widths.insert(stream, port.width);
            }
        }
        Ok(())
    }

    /// Visit each task after its children, including unreachable declarations.
    /// The active path detects containment cycles independently of stream loops.
    /// An explicit stack keeps deeply nested input off the process stack.
    pub(crate) fn summarize_hierarchy<'g, T>(
        &'g self,
        summarize: impl Fn(&'g Task, &BTreeMap<&'g str, T>) -> T,
    ) -> Result<BTreeMap<&'g str, T>, ParseError> {
        let mut complete = BTreeMap::new();
        for root in self.tasks.keys().map(String::as_str) {
            if complete.contains_key(root) {
                continue;
            }
            let mut path = vec![(root, self.tasks[root].tasks.keys())];
            let mut active = BTreeMap::from([(root, 0)]);
            while let Some((parent, children)) = path.last_mut() {
                let parent = *parent;
                let Some(child) = children.next().map(String::as_str) else {
                    let task = &self.tasks[parent];
                    complete.insert(parent, summarize(task, &complete));
                    active.remove(parent);
                    path.pop();
                    continue;
                };
                // Invocation validation diagnoses missing definitions. The AI
                // Engine projection can also query a graph before validation.
                let Some(task) = self.tasks.get(child) else {
                    continue;
                };
                if complete.contains_key(child) {
                    continue;
                }
                if let Some(start) = active.insert(child, path.len()) {
                    let mut cycle: Vec<_> = path[start..].iter().map(|(name, _)| *name).collect();
                    cycle.push(child);
                    return Err(ParseError::Schema {
                        path: format!("tasks.{parent}.tasks.{child}"),
                        message: format!("task hierarchy contains a cycle: {}", cycle.join(" -> ")),
                    });
                }
                path.push((child, task.tasks.keys()));
            }
        }
        Ok(complete)
    }

    /// Reject invalid invoke-site constants and undeclared or non-scalar child
    /// ports at the boundary, before they render invalid Verilog downstream.
    fn validate_literals(&self) -> Result<(), ParseError> {
        for (task_name, task) in &self.tasks {
            for (child_name, instances) in &task.tasks {
                for instance in instances {
                    for (port_name, arg) in &instance.args {
                        if let crate::instance::ArgSource::Literal(value) = &arg.arg {
                            let path =
                                format!("tasks.{task_name}.tasks.{child_name}.args.{port_name}");
                            if !value.is_valid() {
                                return Err(ParseError::Schema {
                                    path,
                                    message: format!(
                                        "invalid constant {value}: the value must fit \
                                         a width of 1..=64 bits"
                                    ),
                                });
                            }
                            // Only a scalar port can take a constant. Every
                            // stream/mmap consumer resolves args by name and
                            // would silently skip the binding, leaving a
                            // child port unconnected.
                            if arg.cat != crate::port::ArgCategory::Scalar {
                                return Err(ParseError::Schema {
                                    path,
                                    message: format!(
                                        "constant {value} bound to a `{}` port; only \
                                         scalar ports take constants",
                                        arg.cat.as_str()
                                    ),
                                });
                            }
                            let port = self
                                .tasks
                                .get(child_name)
                                .and_then(|child| child.port(port_name))
                                .filter(|port| port.name == *port_name)
                                .ok_or_else(|| ParseError::Schema {
                                    path: path.clone(),
                                    message: format!(
                                        "constant {value} has no declared child port \
                                         `{child_name}.{port_name}`"
                                    ),
                                })?;
                            if !port.cat.is_scalar() {
                                return Err(ParseError::Schema {
                                    path,
                                    message: format!(
                                        "constant {value} bound to a declared `{}` port; \
                                         only scalar ports take constants",
                                        port.cat.as_str()
                                    ),
                                });
                            }
                            if value.width != port.width {
                                return Err(ParseError::Schema {
                                    path,
                                    message: format!(
                                        "constant {value} is {} bits wide, but the scalar port \
                                         `{child_name}.{port_name}` is {} bits wide",
                                        value.width, port.width
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Task {
    /// A port carries the largest of its own frame and any child frames
    /// forwarded through it. Local streams terminate at their declaring task.
    fn port_frames<'g>(&'g self, complete: &PortFrames<'g>) -> BTreeMap<&'g str, u32> {
        let mut frames: BTreeMap<_, _> = self
            .ports
            .iter()
            .filter_map(|port| Some((port.name.as_str(), port.frame?)))
            .collect();
        for (child, port, arg) in self.arguments() {
            if let (Some(&frame), Some(outer)) = (complete[child].get(port), arg.name()) {
                if self.port(outer).is_some() {
                    let entry = frames.entry(outer).or_default();
                    *entry = (*entry).max(frame);
                }
            }
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn invalid_invoke_constant_is_rejected_at_the_boundary() {
        let payload = r#"{
            "schema_version": 4, "top": "T", "target": "xilinx-hls", "cflags": [],
            "tasks": {
                "T": {"level": "upper", "srcs": ["T.cpp"], "include_dirs": [], "defines": [], "readable_name": "T", "synth": "hls",
                    "ports": [], "fifos": {},
                    "tasks": {"A": [{"args": {
                        "n": {"arg": {"width": 8, "value": 300}, "cat": "scalar"}
                    }, "step": 0}]}},
                "A": {"level": "lower", "srcs": ["A.cpp"], "include_dirs": [], "defines": [], "readable_name": "A", "synth": "hls",
                    "ports": [{"cat": "scalar", "name": "n", "type": "uint8_t", "width": 8}]}
            }
        }"#;
        let err = TaskGraph::from_json(payload).expect_err("8'd300 must not parse");
        assert!(err.to_string().contains("invalid constant"), "{err}");
        let state = format!(
            r#"{{"version": {}, "graph": {payload}, "flow": {{}}}}"#,
            crate::work_state::VERSION
        );
        let err = crate::WorkState::from_json(&state)
            .expect_err("archiving a graph must not bypass literal validation");
        assert!(err.to_string().contains("invalid constant"), "{err}");
        assert!(err.to_string().contains("graph.tasks.T"), "{err}");
    }

    #[test]
    fn invoke_constant_must_match_declared_scalar_port() {
        let payload = r#"{
            "schema_version": 4, "top": "T", "target": "xilinx-hls",
            "tasks": {
                "T": {"level": "upper", "srcs": ["T.cpp"], "include_dirs": [], "defines": [], "readable_name": "T", "synth": "hls",
                    "tasks": {"A": [{"args": {
                        "n": {"arg": {"width": 32, "value": 1}, "cat": "scalar"}
                    }}]}},
                "A": {"level": "lower", "srcs": ["A.cpp"], "include_dirs": [], "defines": [], "readable_name": "A", "synth": "hls",
                    "ports": [{"cat": "declared_category", "name": "n", "type": "int", "width": 32}]}
            }
        }"#;
        let valid = payload.replace("declared_category", "scalar");
        let graph = TaskGraph::from_json(&valid).expect("constant binds to an actual scalar port");
        let state = crate::WorkState::new(graph);
        assert_eq!(
            crate::WorkState::from_json(&serde_json::to_string(&state).expect("serialize state"))
                .expect("archived scalar constant remains valid"),
            state,
            "an actual scalar constant must survive archived-state parsing",
        );

        let mut cases: Vec<_> = ["istream", "ostream", "mmap", "async_mmap"]
            .into_iter()
            .map(|category| (category, payload.replace("declared_category", category)))
            .collect();
        let mut missing_task = state.graph.clone();
        missing_task.tasks.remove("A");
        cases.push((
            "missing child task",
            serde_json::to_string(&missing_task).expect("serialize missing child task"),
        ));
        let mut missing_port = state.graph.clone();
        missing_port
            .tasks
            .get_mut("A")
            .expect("child task")
            .ports
            .clear();
        cases.push((
            "missing child port",
            serde_json::to_string(&missing_port).expect("serialize missing child port"),
        ));
        let mut wrong_port = state.graph.clone();
        wrong_port.tasks.get_mut("A").expect("child task").ports[0].name = "other".into();
        cases.push((
            "wrong child port name",
            serde_json::to_string(&wrong_port).expect("serialize wrong child port name"),
        ));
        cases.push((
            "literal width mismatch",
            valid.replacen(r#""width": 32"#, r#""width": 8"#, 1),
        ));
        for name in ["n[0]", "n[bad]"] {
            let mut indexed_port = state.graph.clone();
            let child = &mut indexed_port
                .tasks
                .get_mut("T")
                .expect("parent task")
                .tasks
                .get_mut("A")
                .expect("child instances")[0];
            let arg = child.args.remove("n").expect("constant binding");
            child.args.insert(name.into(), arg);
            cases.push((
                name,
                serde_json::to_string(&indexed_port).expect("serialize indexed scalar port"),
            ));
        }

        let mut accepted = Vec::new();
        for (case, malformed) in cases {
            match TaskGraph::from_json(&malformed) {
                Ok(_) => accepted.push((case, "graph")),
                Err(error) => assert!(
                    error.to_string().contains("tasks.T.tasks.A.args.n"),
                    "{case}: {error}"
                ),
            }
            let state = format!(
                r#"{{"version": {}, "graph": {malformed}, "flow": {{}}}}"#,
                crate::work_state::VERSION
            );
            match crate::WorkState::from_json(&state) {
                Ok(_) => accepted.push((case, "state")),
                Err(error) => assert!(
                    error.to_string().contains("graph.tasks.T.tasks.A.args.n"),
                    "{case}: {error}"
                ),
            }
        }
        assert!(
            accepted.is_empty(),
            "constants must require declared scalar ports; accepted: {accepted:?}"
        );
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
        let graph = r#"{"schema_version": 4, "top": "T", "target": "xilinx-hls", "tasks": {}}"#;
        let error = TaskGraph::from_json(graph).expect_err("an absent top task must fail");
        assert!(
            error
                .to_string()
                .contains("at top: top task `T` is not declared"),
            "{error}"
        );

        let state = format!(
            r#"{{"version": {}, "graph": {graph}, "flow": {{}}}}"#,
            crate::work_state::VERSION
        );
        let error = crate::WorkState::from_json(&state)
            .expect_err("persisting the graph must not bypass top validation");
        assert!(
            error
                .to_string()
                .contains("at graph.top: top task `T` is not declared"),
            "{error}"
        );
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
        TaskGraph::from_json(
            r#"{
              "schema_version": 4,
        "cflags": [],
              "top": "Top",
              "target": "xilinx-hls",
              "tasks": {
                "Leaf": {
                    "readable_name": "Leaf",
                  "srcs": ["Leaf.cpp"], "include_dirs": [], "defines": [],
                  "level": "lower",
                  "synth": "hls",
                  "ports": [],
                  "tasks": {},
                  "fifos": {}
                },
                "Top": {
                    "readable_name": "Top",
                  "srcs": ["Top.cpp"], "include_dirs": [], "defines": [],
                  "level": "upper",
                  "synth": "hls",
                  "ports": [],
                  "tasks": {
                    "Leaf": [
                      {"name": "Leaf_0", "args": {}, "step": 0}
                    ]
                  },
                  "fifos": {}
                }
              }
            }"#,
        )
        .expect("graph parses");
    }

    #[test]
    fn every_invoked_task_must_be_declared_even_without_arguments() {
        let graph = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "top": "Top",
            "target": "xilinx-hls",
            "tasks": {
                "Top": {
                    "level": "upper",
                    "srcs": [],
                    "include_dirs": [],
                    "defines": [],
                    "readable_name": "Top",
                    "synth": "hls",
                    "tasks": {"Missing": [{"args": {}}]}
                }
            }
        })
        .to_string();
        let error = TaskGraph::from_json(&graph)
            .expect_err("an argument-less invocation must still resolve its child task");
        assert!(
            error.to_string().contains(
                "at tasks.Top.tasks.Missing: task `Top` invokes undeclared task `Missing`"
            ),
            "{error}"
        );

        let state = format!(
            r#"{{"version": {}, "graph": {graph}, "flow": {{}}}}"#,
            crate::work_state::VERSION
        );
        let error = crate::WorkState::from_json(&state)
            .expect_err("persisted state must not bypass child-task validation");
        assert!(
            error
                .to_string()
                .contains("at graph.tasks.Top.tasks.Missing"),
            "{error}"
        );
    }

    #[test]
    fn recursive_task_hierarchies_are_rejected() {
        let graph = |edges: &[(&str, &str)]| {
            let mut tasks = serde_json::Map::new();
            for &(name, child) in edges {
                let mut children = serde_json::Map::new();
                children.insert(child.to_string(), serde_json::json!([{"args": {}}]));
                tasks.insert(
                    name.to_string(),
                    serde_json::json!({
                        "level": "upper",
                        "srcs": [],
                        "include_dirs": [],
                        "defines": [],
                        "readable_name": name,
                        "synth": "hls",
                        "tasks": children
                    }),
                );
            }
            serde_json::json!({
                "schema_version": SCHEMA_VERSION,
                "top": "A",
                "target": "xilinx-hls",
                "tasks": tasks
            })
            .to_string()
        };

        for (name, edges, cycle) in [
            ("self cycle", vec![("A", "A")], "A -> A"),
            (
                "multi-task cycle",
                vec![("A", "B"), ("B", "A")],
                "A -> B -> A",
            ),
        ] {
            let error = TaskGraph::from_json(&graph(&edges)).expect_err(name);
            assert!(
                error
                    .to_string()
                    .contains(&format!("task hierarchy contains a cycle: {cycle}")),
                "{name}: {error}"
            );
        }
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
            let task = |level: &str, ports: &str, tasks: &str| {
                format!(
                    r#"{{"level": "{level}", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [{ports}],
                        "tasks": {{{tasks}}}, "fifos": {{}}}}"#
                )
            };
            let out = r#"{"cat": "ostream", "name": "out", "type": "int", "width": 32}"#;
            let framed =
                r#"{"cat": "ostream", "name": "out", "type": "int", "width": 32, "frame": 8}"#;
            let top = task(
                "upper",
                "",
                r#""Mid": [{"step": 0, "args": {"out": {"arg": "q", "cat": "ostream"}}}],
                   "Sink": [{"step": 0, "args": {"in": {"arg": "q", "cat": "istream"}}}]"#,
            )
            .replace(
                r#""fifos": {}"#,
                &format!(
                    r#""fifos": {{"q": {{"depth": {depth}, "produced_by": ["Mid", 0],
                                         "consumed_by": ["Sink", 0]}}}}"#
                ),
            );
            let mid = task(
                "upper",
                out,
                r#""Leaf": [{"step": 0, "args": {"out": {"arg": "out", "cat": "ostream"}}}]"#,
            );
            let leaf = task("lower", framed, "");
            let sink = task(
                "lower",
                r#"{"cat": "istream", "name": "in", "type": "int", "width": 32}"#,
                "",
            );
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{"T": {top}, "Mid": {mid}, "Leaf": {leaf},
                    "Sink": {sink}}}}}"#
            )
        };
        let error = TaskGraph::from_json(&graph(4)).expect_err("a frame of 8 in depth 4");
        let message = error.to_string();
        assert!(
            message.contains("stream `q` of task `T` has depth 4"),
            "{message}"
        );
        assert!(message.contains("`Mid.out` moves frames of 8"), "{message}");
        TaskGraph::from_json(&graph(8)).expect("depth 8 holds a frame of 8");
    }

    #[test]
    fn a_task_named_after_a_support_module_is_rejected() {
        let graph = |name: &str| {
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "{name}", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{"{name}": {{"level": "lower", "srcs": [],
                    "include_dirs": [], "defines": [], "synth": "hls", "readable_name": "",
                    "ports": [], "tasks": {{}}, "fifos": {{}}}}}}}}"#
            )
        };
        for name in ["fifo", "relay_station", "axi_crossbar_2x1"] {
            let message = TaskGraph::from_json(&graph(name))
                .expect_err(name)
                .to_string();
            assert!(message.contains(&format!("module `{name}`")), "{message}");
        }
        for name in ["fifos", "axi_crossbar_2", "axi_crossbar_axb"] {
            TaskGraph::from_json(&graph(name)).expect(name);
        }
    }

    #[test]
    fn a_named_argument_binds_a_declared_port_of_its_category() {
        // `Child` takes the scalar `n` and the stream array `in`; `T` binds
        // `bound` to `child_port` with category `cat`.
        let graph = |child_port: &str, bound: &str, cat: &str, chan_count: &str| {
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{
                    "T": {{"level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "",
                        "ports": [{{"cat": "istream", "name": "s", "type": "int", "width": 32}}],
                        "tasks": {{"Child": [{{"args": {{
                            "{child_port}": {{"arg": "{bound}", "cat": "{cat}"}}}}}}]}},
                        "fifos": {{
                            "s": {{"consumed_by": ["Child", 0]}},
                            "q": {{"depth": 2}}}}}},
                    "Child": {{"level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [
                            {{"cat": "scalar", "name": "n", "type": "int", "width": 32}},
                            {{"cat": "istreams", "name": "in", "type": "int", "width": 32
                              {chan_count}}},
                            {{"cat": "ostream", "name": "out", "type": "int", "width": 32}}],
                        "tasks": {{}}, "fifos": {{}}}}}}}}"#
            )
        };
        TaskGraph::from_json(&graph("in[1]", "s", "istream", r#", "chan_count": 2"#))
            .expect("an in-range channel of `in`");
        TaskGraph::from_json(&graph("in[0]", "s", "istream", ""))
            .expect("an archived stream array without a count has one channel");
        for (port, bound, cat, problem) in [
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
            let message = TaskGraph::from_json(&graph(port, bound, cat, r#", "chan_count": 2"#))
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
    fn stream_bindings_have_one_element_width() {
        let graph = || {
            serde_json::json!({
                "schema_version": SCHEMA_VERSION,
                "top": "Top",
                "target": "xilinx-hls",
                "tasks": {
                    "Top": {
                        "level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Top",
                        "ports": [{"cat": "istreams", "name": "arrays", "type": "int",
                                   "width": 32, "chan_count": 1}],
                        "tasks": {
                            "FrameSink": [{"args": {
                                "in": {"arg": "arrays[0]", "cat": "iframes"}
                            }}],
                            "Producer": [{"args": {
                                "out": {"arg": "q", "cat": "ostream"}
                            }}],
                            "Sink": [{"args": {
                                "in": {"arg": "q", "cat": "istream"}
                            }}]
                        },
                        "fifos": {
                            "arrays[0]": {"consumed_by": ["FrameSink", 0]},
                            "q": {"depth": 4, "produced_by": ["Producer", 0],
                                  "consumed_by": ["Sink", 0]}
                        }
                    },
                    "FrameSink": {
                        "level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "FrameSink",
                        "ports": [{"cat": "iframes", "name": "in", "type": "int",
                                   "width": 32, "frame": 4}]
                    },
                    "Producer": {
                        "level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Producer",
                        "ports": [{"cat": "ostream", "name": "out", "type": "int",
                                   "width": 32}]
                    },
                    "Sink": {
                        "level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Sink",
                        "ports": [{"cat": "istream", "name": "in", "type": "int",
                                   "width": 32}]
                    }
                }
            })
        };
        TaskGraph::from_json(&graph().to_string()).expect("matching stream widths");

        let reject = |malformed: serde_json::Value, path: &str, detail: &str| {
            let raw = malformed.to_string();
            let error = TaskGraph::from_json(&raw).expect_err("stream widths must agree");
            assert!(
                error.to_string().contains(path) && error.to_string().contains(detail),
                "{error}"
            );

            let state = serde_json::json!({
                "version": crate::work_state::VERSION,
                "graph": malformed,
                "flow": {}
            })
            .to_string();
            let error = crate::WorkState::from_json(&state)
                .expect_err("persisted state must not bypass stream width validation");
            assert!(
                error.to_string().contains(&format!("graph.{path}"))
                    && error.to_string().contains(detail),
                "{error}"
            );
        };

        let mut frame = graph();
        frame["tasks"]["FrameSink"]["ports"][0]["width"] = serde_json::json!(64);
        reject(
            frame,
            "tasks.Top.tasks.FrameSink.args.in",
            "`FrameSink.in` has 64-bit elements",
        );

        let mut fifo = graph();
        fifo["tasks"]["Sink"]["ports"][0]["width"] = serde_json::json!(64);
        reject(
            fifo,
            "tasks.Top.fifos.q",
            "binds both 32-bit and 64-bit child ports",
        );
    }

    #[test]
    fn an_upper_task_takes_a_whole_mmaps_or_hmap_of_its_shape() {
        // `T` hands its mmaps `a` (2 regions) and its hmap `h` (2 channels of
        // 1024 elements) to the upper task `Mid`, whose hmap port `g` has
        // `chan_size` elements a channel.
        let graph = |h_bound: &str, chan_size: u32| {
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{
                    "T": {{"level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [
                            {{"cat": "mmap", "name": "a[0]", "type": "int*", "width": 32}},
                            {{"cat": "mmap", "name": "a[1]", "type": "int*", "width": 32}},
                            {{"cat": "mmap", "name": "h", "type": "int*", "width": 32,
                              "chan_count": 2, "chan_size": 1024}}],
                        "tasks": {{"Mid": [{{"args": {{
                            "m[0]": {{"arg": "a[0]", "cat": "mmap"}},
                            "m[1]": {{"arg": "a[1]", "cat": "mmap"}},
                            "g": {{"arg": "{h_bound}", "cat": "mmap"}}}}}}]}},
                        "fifos": {{}}}},
                    "Mid": {{"level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [
                            {{"cat": "mmap", "name": "m[0]", "type": "int*", "width": 32}},
                            {{"cat": "mmap", "name": "m[1]", "type": "int*", "width": 32}},
                            {{"cat": "mmap", "name": "g", "type": "int*", "width": 32,
                              "chan_count": 2, "chan_size": {chan_size}}}],
                        "tasks": {{}}, "fifos": {{}}}}}}}}"#
            )
        };
        TaskGraph::from_json(&graph("h", 1024)).expect("an mmaps and an hmap of its shape");
        for (bound, chan_size) in [("h", 2048), ("a[0]", 1024)] {
            let message = TaskGraph::from_json(&graph(bound, chan_size))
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
            serde_json::json!({
                "schema_version": SCHEMA_VERSION,
                "top": "T",
                "target": "xilinx-hls",
                "tasks": {
                    "T": {
                        "level": "lower",
                        "srcs": [],
                        "include_dirs": [],
                        "defines": [],
                        "readable_name": "T",
                        "synth": "hls",
                        "ports": [{"cat": "scalar", "name": "n", "type": "int", "width": width}]
                    }
                }
            })
            .to_string()
        };
        let error = TaskGraph::from_json(&graph(0))
            .expect_err("a zero-width port cannot be represented in RTL");
        assert!(
            error.to_string().contains("at tasks.T.ports[0].width")
                && error
                    .to_string()
                    .contains("port `n` of task `T` has width 0"),
            "{error}"
        );
        TaskGraph::from_json(&graph(1)).expect("a one-bit port");
    }

    #[test]
    fn a_stream_of_depth_zero_is_rejected() {
        let graph = |depth: u32| {
            let task = |level: &str, cat: &str, tasks: &str, fifos: &str| {
                format!(
                    r#"{{"level": "{level}", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "",
                        "ports": [{{"cat": "{cat}", "name": "s", "type": "int", "width": 32}}],
                        "tasks": {{{tasks}}}, "fifos": {{{fifos}}}}}"#
                )
            };
            let top = task(
                "upper",
                "scalar",
                r#""P": [{"args": {"s": {"arg": "q", "cat": "ostream"}}}],
                   "C": [{"args": {"s": {"arg": "q", "cat": "istream"}}}]"#,
                &format!(
                    r#""q": {{"depth": {depth}, "produced_by": ["P", 0],
                              "consumed_by": ["C", 0]}}"#
                ),
            );
            let producer = task("lower", "ostream", "", "");
            let consumer = task("lower", "istream", "", "");
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{"T": {top}, "P": {producer}, "C": {consumer}}}}}"#
            )
        };
        let message = TaskGraph::from_json(&graph(0))
            .expect_err("a stream of depth 0")
            .to_string();
        assert!(
            message.contains("tasks.T.fifos.q.depth") && message.contains("depth 0"),
            "{message}"
        );
        TaskGraph::from_json(&graph(1)).expect("a stream of depth 1");
    }

    #[test]
    fn a_frame_of_zero_elements_is_rejected() {
        let graph = |frame: u32| {
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{
                    "T": {{"level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [],
                        "tasks": {{"P": [{{"args": {{"o": {{"arg": "q", "cat": "oframes"}}}}}}],
                                  "C": [{{"args": {{"i": {{"arg": "q", "cat": "istream"}}}}}}]}},
                        "fifos": {{"q": {{"depth": 2, "produced_by": ["P", 0],
                                         "consumed_by": ["C", 0]}}}}}},
                    "P": {{"level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [{{"cat": "oframes",
                        "name": "o", "type": "int", "width": 32, "frame": {frame}}}],
                        "tasks": {{}}, "fifos": {{}}}},
                    "C": {{"level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "", "ports": [{{"cat": "istream",
                        "name": "i", "type": "int", "width": 32}}],
                        "tasks": {{}}, "fifos": {{}}}}}}}}"#
            )
        };
        let message = TaskGraph::from_json(&graph(0))
            .expect_err("a frame of 0")
            .to_string();
        assert!(message.contains("tasks.P.ports[0].frame"), "{message}");
        let graph = TaskGraph::from_json(&graph(2)).expect("a frame of 2");
        let channel = graph
            .frame_channel(&graph.tasks["T"], "q")
            .expect("a channel");
        assert_eq!((channel.frame, channel.banks), (2, 2));
    }

    #[test]
    fn rings_require_a_top_frame_stream_and_power_of_two_slots() {
        let graph = |slots: u32| {
            serde_json::json!({
                "schema_version": SCHEMA_VERSION,
                "top": "Top",
                "target": "xilinx-vitis",
                "tasks": {
                    "Top": {
                        "level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Top",
                        "ports": [{
                            "cat": "istream", "name": "in", "type": "int", "width": 32,
                            "ring": slots
                        }],
                        "tasks": {"Leaf": [{"args": {
                            "in": {"arg": "in", "cat": "istream"}
                        }}]},
                        "fifos": {"in": {"consumed_by": ["Leaf", 0]}}
                    },
                    "Leaf": {
                        "level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Leaf",
                        "ports": [{
                            "cat": "istream", "name": "in", "type": "int", "width": 32,
                            "frame": 8
                        }]
                    }
                }
            })
            .to_string()
        };

        let reject = |malformed: &str, path: &str, detail: &str| {
            let error = TaskGraph::from_json(malformed).expect_err("a malformed ring must fail");
            assert!(
                error.to_string().contains(path) && error.to_string().contains(detail),
                "{error}"
            );

            let state = format!(
                r#"{{"version": {}, "graph": {malformed}, "flow": {{}}}}"#,
                crate::work_state::VERSION
            );
            let error = crate::WorkState::from_json(&state)
                .expect_err("persisted state must not bypass ring validation");
            assert!(error.to_string().contains(&format!("graph.{path}")));
        };

        for slots in [0, 3] {
            let malformed = graph(slots);
            reject(
                &malformed,
                "tasks.Top.ports[0].ring",
                &format!("has {slots} slots"),
            );
        }
        for slots in [1, 4] {
            TaskGraph::from_json(&graph(slots)).expect("a power-of-two ring size");
        }

        let mut non_top: serde_json::Value = serde_json::from_str(&graph(4)).expect("ring graph");
        non_top["tasks"]["Top"]["ports"][0]
            .as_object_mut()
            .expect("top port")
            .remove("ring");
        non_top["tasks"]["Leaf"]["ports"][0]["ring"] = serde_json::json!(4);
        reject(
            &non_top.to_string(),
            "tasks.Leaf.ports[0].ring",
            "only a stream port of the upper top task",
        );

        let mut no_frame: serde_json::Value = serde_json::from_str(&graph(4)).expect("ring graph");
        no_frame["tasks"]["Leaf"]["ports"][0]
            .as_object_mut()
            .expect("leaf port")
            .remove("frame");
        reject(
            &no_frame.to_string(),
            "tasks.Top.ports[0].ring",
            "reaches a frame port",
        );

        let mut upper_frame: serde_json::Value =
            serde_json::from_str(&graph(4)).expect("ring graph");
        upper_frame["tasks"]["Leaf"]["ports"][0]
            .as_object_mut()
            .expect("leaf port")
            .remove("frame");
        upper_frame["tasks"]["Top"]["ports"][0]["frame"] = serde_json::json!(8);
        reject(
            &upper_frame.to_string(),
            "tasks.Top.ports[0].ring",
            "reaches a frame port",
        );

        for target in ["xilinx-hls", "xilinx-slash"] {
            let mut non_vitis: serde_json::Value =
                serde_json::from_str(&graph(4)).expect("ring graph");
            non_vitis["target"] = serde_json::json!(target);
            reject(
                &non_vitis.to_string(),
                "tasks.Top.ports[0].ring",
                "rings exist only in `xilinx-vitis` graphs",
            );
        }
    }

    #[test]
    fn an_async_mmap_element_is_a_power_of_two_of_bytes() {
        let graph = |width: u32| {
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "L", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{"L": {{"level": "lower", "srcs": [],
                    "include_dirs": [], "defines": [], "synth": "hls", "readable_name": "",
                    "ports": [{{"cat": "async_mmap", "name": "mem", "type": "Elem",
                    "width": {width}}}], "tasks": {{}}, "fifos": {{}}}}}}}}"#
            )
        };
        for (width, padded) in [(96, 128), (24, 32), (1, 8)] {
            let message = TaskGraph::from_json(&graph(width))
                .expect_err("not a power of two of bytes")
                .to_string();
            assert!(
                message.contains("tasks.L.ports[0].width")
                    && message.contains(&format!("pad the element type to {padded} bits")),
                "{message}"
            );
        }
        let message = TaskGraph::from_json(&graph(u32::MAX))
            .expect_err("an unrepresentable next power of two must be rejected without a panic")
            .to_string();
        assert!(
            message.contains("tasks.L.ports[0].width")
                && message.contains("power-of-two width representable in 32 bits"),
            "{message}"
        );
        for width in [8, 128, 512] {
            TaskGraph::from_json(&graph(width)).expect("a power of two of bytes");
        }
    }

    #[test]
    fn feedback_fifo_resolves_both_ports_of_one_instance() {
        // The graph for invoke(Feedback, q, q). Only the writer moves frames.
        let graph = |input: ArgCategory, frame: Option<u32>| {
            serde_json::json!({
                "schema_version": SCHEMA_VERSION, "top": "Top", "target": "xilinx-hls",
                "tasks": {
                    "Top": {"level": "upper", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Top",
                        "tasks": {"Feedback": [{"args": {
                            "in": {"arg": "q", "cat": input}, "out": {"arg": "q", "cat": "oframes"}
                        }}]},
                        "fifos": {"q": {"depth": 16, "produced_by": ["Feedback", 0],
                                                     "consumed_by": ["Feedback", 0]}}},
                    "Feedback": {"level": "lower", "srcs": [], "include_dirs": [], "defines": [],
                        "synth": "hls", "readable_name": "Feedback", "ports": [
                            {"name": "in", "cat": input, "type": "int", "width": 32, "frame": frame},
                            {"name": "out", "cat": "oframes", "type": "int", "width": 32, "frame": 8}
                        ]}
                }
            }).to_string()
        };
        let mixed = TaskGraph::from_json(&graph(ArgCategory::Istream, None)).expect("feedback");
        assert_eq!(
            mixed.frame_channel(&mixed.tasks["Top"], "q"),
            Some(FrameChannel {
                frame: 8,
                banks: 2,
                producer_view: true,
                consumer_view: false
            }),
            "the writer's frame view and reader's element port share one channel",
        );
        let error = TaskGraph::from_json(&graph(ArgCategory::Iframes, Some(4)))
            .expect_err("the reader and writer of a feedback FIFO must agree on frame size");
        assert!(matches!(error, ParseError::FrameChannel { .. }), "{error}");
    }

    #[test]
    fn a_ring_reaches_a_pl_leafs_frame_port_through_upper_tasks() {
        // What tapacc emits for a Vitis top whose stream arguments reach a PL
        // leaf's `[[tapa::frame(64)]]` stream ports through `Mid`.
        let task = |level: &str, ports: &str, tasks: &str| {
            format!(
                r#"{{"level": "{level}", "srcs": [], "include_dirs": [], "defines": [],
                    "synth": "hls", "readable_name": "", "ports": [{ports}],
                    "tasks": {{{tasks}}}, "fifos": {{}}}}"#
            )
        };
        let port = |cat: &str, name: &str, extra: &str| {
            format!(r#"{{"cat": "{cat}", "name": "{name}", "type": "float", "width": 32{extra}}}"#)
        };
        let invoke = |child: &str, input: &str, output: &str| {
            format!(
                r#""{child}": [{{"step": 0, "args": {{
                    "in": {{"arg": "{input}", "cat": "istream"}},
                    "out": {{"arg": "{output}", "cat": "ostream"}}}}}}]"#
            )
        };
        let top = task(
            "upper",
            &format!(
                "{}, {}",
                port("istream", "rows", r#", "ring": 4"#),
                port("ostream", "cols", r#", "ring": 8"#)
            ),
            &invoke("Mid", "rows", "cols"),
        );
        let mid = task(
            "upper",
            &format!(
                "{}, {}",
                port("istream", "in", ""),
                port("ostream", "out", "")
            ),
            &invoke("Turn", "in", "out"),
        );
        let turn = task(
            "lower",
            &format!(
                "{}, {}",
                port("istream", "in", r#", "frame": 64"#),
                port("ostream", "out", r#", "frame": 64"#)
            ),
            "",
        );
        let graph = TaskGraph::from_json(&format!(
            r#"{{"schema_version": {SCHEMA_VERSION}, "top": "Top", "target": "xilinx-vitis",
                "cflags": [], "tasks": {{"Top": {top}, "Mid": {mid}, "Turn": {turn}}}}}"#
        ))
        .expect("graph");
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
        // A port spec is `cat` or `cat:frame`.
        let port = |name: &str, spec: &str| {
            let (cat, frame) = spec.split_once(':').unwrap_or((spec, ""));
            let frame = if frame.is_empty() {
                String::new()
            } else {
                format!(r#", "frame": {frame}"#)
            };
            format!(r#"{{"cat": "{cat}", "name": "{name}", "type": "int", "width": 32{frame}}}"#)
        };
        let bind = |child: &str, port: &str, arg: &str, spec: &str| {
            let cat = spec.split(':').next().unwrap_or(spec);
            format!(
                r#""{child}": [{{"step": 0, "args": {{"{port}": {{"arg": "{arg}", "cat": "{cat}"}}}}}}]"#
            )
        };
        let task = |level: &str, synth: &str, ports: &str, tasks: &str, fifos: &str| {
            format!(
                r#"{{"level": "{level}", "srcs": [], "include_dirs": [], "defines": [],
                    "synth": "{synth}", "readable_name": "", "ports": [{ports}],
                    "tasks": {{{tasks}}}, "fifos": {{{fifos}}}}}"#
            )
        };
        let graph = |tasks: &[(&str, String)]| {
            let tasks: Vec<String> = tasks
                .iter()
                .map(|(n, t)| format!(r#""{n}": {t}"#))
                .collect();
            format!(
                r#"{{"schema_version": {SCHEMA_VERSION}, "top": "T", "target": "xilinx-hls",
                    "cflags": [], "tasks": {{{}}}}}"#,
                tasks.join(", ")
            )
        };
        // T streams `q` from `Src.out` to `Dst.in`.
        let pair = |out: &str, input: &str, dst_synth: &str| {
            let q = r#""q": {"depth": 16, "produced_by": ["Src", 0], "consumed_by": ["Dst", 0]}"#;
            let tasks = format!(
                "{}, {}",
                bind("Src", "out", "q", out),
                bind("Dst", "in", "q", input)
            );
            graph(&[
                ("T", task("upper", "hls", "", &tasks, q)),
                ("Src", task("lower", "hls", &port("out", out), "", "")),
                ("Dst", task("lower", dst_synth, &port("in", input), "", "")),
            ])
        };
        let rejects = |json: String, needle: &str| {
            let message = TaskGraph::from_json(&json)
                .expect_err("rejected")
                .to_string();
            assert!(message.contains(needle), "{message}");
        };
        TaskGraph::from_json(&pair("oframes:8", "istream", "hls")).expect("view to stream");
        TaskGraph::from_json(&pair("ostream", "iframes:8", "aie")).expect("PLIO into an AIE view");
        rejects(
            pair("oframes:8", "iframes:4", "hls"),
            "stream `q` of task `T` cannot be a frame channel: its producer moves frames of 8 \
             elements and its consumer frames of 4",
        );
        // A PL frame port at a PLIO gets its channel in the PL kernel's top.
        TaskGraph::from_json(&pair("oframes:8", "istream", "aie")).expect("PL view into a PLIO");

        // `Dst` is an upper task handing its own port `in` to `View`'s frame
        // port `in`, or `z`, which it neither declares nor takes.
        let through = |arg: &str| {
            let q = r#""q": {"depth": 16, "produced_by": ["Src", 0], "consumed_by": ["Dst", 0]}"#;
            let tasks = format!(
                "{}, {}",
                bind("Src", "out", "q", "ostream"),
                bind("Dst", "in", "q", "istream")
            );
            graph(&[
                ("T", task("upper", "hls", "", &tasks, q)),
                ("Src", task("lower", "hls", &port("out", "ostream"), "", "")),
                (
                    "Dst",
                    task(
                        "upper",
                        "hls",
                        &port("in", "istream"),
                        &bind("View", "in", arg, "iframes"),
                        "",
                    ),
                ),
                (
                    "View",
                    task("lower", "hls", &port("in", "iframes:8"), "", ""),
                ),
            ])
        };
        let g = TaskGraph::from_json(&through("in")).expect("a view through an upper task");
        assert_eq!(g.view_frame("Dst", "in"), Some(8));
        assert_eq!(g.view_frame("Src", "out"), None);
        rejects(
            through("z"),
            "`z` is bound to `in`, but `Dst` declares no port or FIFO `z`",
        );

        // A leaf top has no task to hold a frame channel.
        rejects(
            graph(&[("T", task("lower", "hls", &port("in", "iframes:8"), "", ""))]),
            "a top task's frame port has no task to hold its frame channel",
        );
    }
}
