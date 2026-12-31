//! The AI Engine partition of a task graph.
//!
//! Tasks tagged `synth: aie` form one ADF graph. tapacc has already resolved
//! the attributes, the `--target TASK:aie` mappings and the propagation down
//! an upper task, so each leaf's tag says where it runs. An upper task whose
//! subtree mixes PL and AI Engine leaves is first inlined into its parent
//! (see `by_fabric`), which leaves every PL↔AI Engine stream a FIFO the
//! top declares. [`AiePartition::derive`] then flattens the AI Engine tasks
//! into kernels and classifies every stream they touch: a FIFO between two AI
//! Engine tasks is an AI Engine net, and a FIFO between a PL task and an AI
//! Engine task is a PLIO. When the top itself is on the AI Engine, a stream
//! argument of the top is a GMIO, whose frames the host moves, or where only
//! PL drives the graph a PLIO to a ring in a PL kernel TAPA builds for the
//! top ([`TopFrames`]).

pub mod package;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::Saturating;

use self::package::AieTile;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, EndpointRole, InterconnectDefinition};
use crate::port::{
    matches_array_name, private_prefix_with, rtl_identifier, sanitize_identifier_name, ArgCategory,
    IdentifierPrefix, Port, MAX_AXI_BEAT_BITS,
};
use crate::synth_target::SynthTarget;
use crate::task::{visit_instances, Invocation, PortDeclarations, Task, TaskLevel};
use crate::transforms::{
    append_scope, argument, backfill_endpoints, expansion_counts, instance_list, lift_fifos,
    scoped_args, scoped_name, with_tasks,
};
use crate::{ring_count_plio, ring_plio, PortBinding, TaskGraph};

/// Why a task graph has no valid AI Engine partition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AieError(pub String);

/// How a kernel uses a physical channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRole {
    Stream,
    Frame,
    /// Memory channels and output counts are outside the task FIFO graph.
    Auxiliary,
}

/// Producer and consumer on the array, each with its kernel index and role.
pub type StreamEndpoints = (Option<(usize, ChannelRole)>, Option<(usize, ChannelRole)>);

/// The AI Engine half of a design.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiePartition {
    /// One per AI Engine leaf instance, in task-graph order.
    pub kernels: Vec<AieKernel>,
    /// The streams the kernels read and write.
    pub streams: Vec<AieStream>,
    /// Some kernel is invoked detached and never returns: the graph runs
    /// until the host ends it.
    pub run_forever: bool,
    /// The top itself is on the AI Engine: no task runs on the PL and the
    /// top takes no memory, so there is no PL kernel of the user's (tapacc
    /// keeps an AI Engine top there only then). Its stream arguments move
    /// frames as [`TopFrames`] says, and its scalars are runtime parameters.
    pub pl_less: bool,
}

/// How a PL-less top's stream arguments reach the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopFrames {
    /// By GMIO, where the board's own processor drives the graph.
    Gmio,
    /// Through rings in device memory, where only PL drives the graph (a
    /// VCK5000): TAPA builds a PL kernel named after the top holding one
    /// ring per argument (see [`crate::Ring`]), each with a PLIO to the
    /// graph ([`RingPlio`]).
    Rings,
}

/// One AI Engine leaf instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieKernel {
    /// Identifier unique in the partition: the sanitized instance path.
    pub name: String,
    /// The task graph name of the task.
    pub task: String,
    /// The qualified C++ function the generated kernel invokes.
    pub call: String,
    /// The task's parameters, in declaration order.
    pub ports: Vec<AieKernelPort>,
    /// The tile assigned by a manual pin or by the AI Engine placer.
    pub location: Option<AieTile>,
    /// The bytes of the task's local variables, which the kernel's stack
    /// must hold on top of its own needs.
    pub stack_bytes: Option<u32>,
    /// Keep stream accesses behind earlier writes. A read that overtakes
    /// a write on a stream cycle can deadlock the kernel. This ordering
    /// also applies to every kernel with an `async_mmap` port.
    pub ordered: bool,
}

/// One parameter of an AI Engine kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieKernelPort {
    /// The task's parameter name.
    pub name: String,
    pub kind: AiePortKind,
}

/// Partition stream indices of one kernel parameter. A one-lane array
/// still passes a tuple, while a single output ring has a count PLIO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AieChannels {
    Single { stream: usize, count: Option<usize> },
    Array(Vec<usize>),
}

/// What a kernel parameter carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiePortKind {
    Streams {
        input: bool,
        channels: AieChannels,
        /// Frame size in 32-bit words at this kernel end, if framed.
        frame_words: Option<u32>,
    },
    /// A top argument supplied at run time or a literal fixed at the invoke site.
    Scalar {
        ctype: String,
        width: u32,
        value: ArgSource,
    },
    /// An `async_mmap` port, served from the PL over PLIO.
    Memory(AieMemoryPort),
}

/// An AI Engine task's `async_mmap` port: the PLIO channels of each
/// direction its body uses, served by PL movers in channel order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieMemoryPort {
    /// The top task's memory argument the port is bound to.
    pub memory: Box<str>,
    /// Index in [`AiePartition::streams`] where the enabled channels in
    /// [`Self::channels`] begin. Disabled channels take no slot.
    pub first_stream: usize,
    /// The PL tasks serving the enabled directions.
    pub movers: crate::AieMovers,
    /// Whether a present write mover also returns acknowledgements.
    pub write_responses: bool,
}

/// The ports of the movers (tapa/base/mover.h): `serve_reads(mem,
/// requests, data)` and `serve_writes(mem, requests[, responses])`.
#[derive(Clone, Copy)]
struct MoverPort {
    name: &'static str,
    cat: ArgCategory,
}

const MEM: MoverPort = MoverPort::new("mem", ArgCategory::AsyncMmap);
const REQUESTS: MoverPort = MoverPort::new("requests", ArgCategory::Istream);
const DATA: MoverPort = MoverPort::new("data", ArgCategory::Ostream);
const RESPONSES: MoverPort = MoverPort::new("responses", ArgCategory::Ostream);

impl AieMemoryPort {
    /// PLIO suffixes and the corresponding ADF wrapper arguments.
    pub const CHANNEL_NAMES: [&str; 4] = ["read_addr", "read_data", "write", "write_resp"];

    /// The stream index and whether it feeds the kernel, in argument order:
    /// read requests, read data, writes and write replies.
    #[must_use]
    pub fn channels(&self) -> [Option<(usize, bool)>; 4] {
        self.pins()
            .map(|pin| pin.map(|(_, pin, i)| (i, pin.cat.is_output_stream())))
    }

    fn pins(&self) -> [Option<(&str, MoverPort, usize)>; 4] {
        let reads = self.movers.reads.as_deref();
        let writes = self.movers.writes.as_deref();
        let responses = writes.filter(|_| self.write_responses);
        // Only a present mover advances the index. A malformed range must
        // stay out of bounds, including past the last representable index.
        let mut streams = self.first_stream..=usize::MAX;
        [
            (reads, REQUESTS),
            (reads, DATA),
            (writes, REQUESTS),
            (responses, RESPONSES),
        ]
        .map(|(mover, pin)| Some((mover?, pin, streams.next().unwrap_or(usize::MAX))))
    }
}

impl MoverPort {
    const fn new(name: &'static str, cat: ArgCategory) -> Self {
        Self { name, cat }
    }

    /// The generated tasks have no call in the source graph to check them.
    fn resolve<'g>(
        self,
        graph: &'g TaskGraph,
        mover: &str,
        width: u32,
    ) -> Result<&'g Port, AieError> {
        let owner = task(graph, mover)?;
        if owner.level != TaskLevel::Lower || owner.synth == SynthTarget::Aie {
            return Err(AieError(format!(
                "the mover `{mover}` must be a PL leaf task"
            )));
        }
        if owner.ports.len() > 3 {
            return Err(AieError(format!(
                "the mover `{mover}` takes memory, requests and at most one reply port"
            )));
        }
        let Self { name, cat } = self;
        let port = owner
            .port(name)
            .ok_or_else(|| AieError(format!("the mover `{mover}` has no port `{name}`")))?;
        if (port.cat, port.width, port.frame) != (cat, width, None) {
            return Err(AieError(format!(
                "the mover port `{mover}.{name}` must be a {width}-bit `{}` without frames",
                cat.as_str()
            )));
        }
        Ok(port)
    }
}

/// A stream between two kernels, or between a kernel and the PL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieStream {
    /// Identifier: for a PLIO, the PLIO logical name, which is also the name
    /// of the PL kernel's AXIS port; for a net, the sanitized FIFO path.
    pub name: String,
    /// The FIFO's name in the task that declares it.
    pub fifo: String,
    /// 32-bit words per element.
    pub words: u32,
    /// Elements per frame on the AIE side, or `None` for a stream port.
    pub frame: Option<u32>,
    pub kind: AieStreamKind,
    /// A PLIO of a PL-less top's ring ([`TopFrames::Rings`]), for the
    /// top's stream argument [`Self::fifo`].
    pub ring: Option<RingPlio>,
}

/// What a PLIO of a PL-less top's ring carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingPlio {
    /// The argument's frames, between its ring and the kernel port the
    /// argument reaches.
    Frames,
    /// For an output argument: the frames a run released on it, one 32-bit
    /// word from the kernel writing them once its task returns. The PL
    /// kernel is done once every count is in and that many frames are in
    /// memory.
    Count,
}

/// How an AI Engine stream connects to its peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AieStreamKind {
    /// A PL↔AI Engine stream: `input` when the PL produces it.
    Plio { input: bool, width: u32 },
    /// An AI Engine↔AI Engine stream of `depth_words` 32-bit words.
    Net { depth_words: u32 },
    /// A stream argument of a PL-less top ([`AiePartition::pl_less`]): one
    /// GMIO transfer per frame between host memory and a kernel's frame
    /// port, `input` when the host writes it.
    Gmio { input: bool },
}

/// ADF counts both FIFO depths and frame sizes in 32-bit words.
fn word_count(what: &str, name: &str, elements: u32, words: u32) -> Result<u32, AieError> {
    elements.checked_mul(words).ok_or_else(|| {
        AieError(format!(
            "AI Engine {what} `{name}` holds {elements} elements of {words} words each, \
             exceeding the representable size of {} 32-bit words",
            u32::MAX
        ))
    })
}

fn frame_words(name: &str, frame: Option<u32>, words: u32) -> Result<Option<u32>, AieError> {
    frame
        .map(|n| word_count("frame on", name, n, words))
        .transpose()
}

impl Port {
    /// Streams and asynchronous memory transfer whole AI Engine words.
    /// Each memory element must also fit one AXI beat.
    pub(crate) fn aie_transfer_words(&self, task: &str) -> Result<u32, AieError> {
        if self.cat == ArgCategory::AsyncMmap {
            if !valid_memory_width(self.width) {
                return Err(AieError(format!(
                    "the async_mmap port `{}` of the AI Engine task `{task}` has {}-bit \
                     elements. Use a power-of-two width from 32 to {MAX_AXI_BEAT_BITS} bits",
                    self.name, self.width
                )));
            }
        } else if self.width == 0 || !self.width.is_multiple_of(u32::BITS) {
            return Err(AieError(format!(
                "stream `{}` of AI Engine task `{task}` carries {}-bit elements. \
                 An AI Engine stream element must be a multiple of 32 bits",
                self.name, self.width
            )));
        }
        Ok(self.width / u32::BITS)
    }

    /// Check both persisted annotations and requests read directly from a
    /// graph. The PL projection carries the same metadata on its HLS top.
    pub(crate) fn requested_plio(&self, task: &str, port: &str) -> Result<Option<u32>, AieError> {
        match self.aie_plio {
            Some(bits) if !PLIO_WIDTHS.contains(&bits) => Err(AieError(format!(
                "PLIO width of `{task}.{port}` is {bits}, expected 32, 64 or 128"
            ))),
            Some(_) if self.plio_axis_width().is_none() => Err(AieError(format!(
                "PLIO `{task}.{port}` requires a stream carrying whole 32-bit words"
            ))),
            width => Ok(width),
        }
    }

    /// Width of the PL kernel's AXIS port for this crossing. The PL adapter
    /// transfers a whole number of beats per element, with no padding.
    #[must_use]
    pub fn plio_axis_width(&self) -> Option<u32> {
        let limit = self.aie_plio.filter(|_| self.cat.is_stream())?;
        plio_beat(u64::from(self.width), limit)
    }
}

fn word_bits(words: u32) -> u64 {
    u64::from(words) * u64::from(u32::BITS)
}

/// The widest whole-word beat dividing both an element and the PLIO.
fn plio_beat(bits: u64, limit: u32) -> Option<u32> {
    if bits == 0 || !PLIO_WIDTHS.contains(&limit) {
        return None;
    }
    PLIO_WIDTHS
        .into_iter()
        .rev()
        .find(|&w| w <= limit && bits.is_multiple_of(u64::from(w)))
}

fn valid_memory_width(bits: u32) -> bool {
    crate::port::platform_axi_width(bits) == bits
}

impl AieStreamKind {
    fn plio(input: bool, words: u32) -> Self {
        Self::Plio {
            input,
            width: plio_beat(word_bits(words), MAX_PLIO_BITS).expect("whole 32-bit words"),
        }
    }

    fn net(name: &str, depth: Option<u32>, words: u32) -> Result<Self, AieError> {
        Ok(Self::Net {
            depth_words: word_count("FIFO", name, depth.unwrap_or(0), words)?,
        })
    }
}

impl AieStream {
    /// The full element width, even for a supplied word count too large for a PL port.
    #[must_use]
    pub fn element_bits(&self) -> u64 {
        word_bits(self.words)
    }

    /// Bits in each beat at the PL kernel, if this is a PLIO.
    #[must_use]
    pub fn plio_axis_width(&self) -> Option<u32> {
        let AieStreamKind::Plio { width, .. } = self.kind else {
            return None;
        };
        plio_beat(self.element_bits(), width)
    }

    /// A stream argument of a PL-less top, excluding an output's count.
    #[must_use]
    pub fn is_top_frame(&self) -> bool {
        matches!(self.kind, AieStreamKind::Gmio { .. }) || self.ring == Some(RingPlio::Frames)
    }

    /// 32-bit words per frame, or `None` for an unframed stream.
    pub fn frame_words(&self) -> Result<Option<u32>, AieError> {
        frame_words(&self.name, self.frame, self.words)
    }
}

/// Legal PLIO beat widths in bits, in ascending order.
pub const PLIO_WIDTHS: [u32; 3] = [32, 64, 128];
const MAX_PLIO_BITS: u32 = PLIO_WIDTHS[PLIO_WIDTHS.len() - 1];

impl AiePartition {
    /// The AI Engine partition, if the design runs on the array.
    pub fn derive(graph: &TaskGraph, top_frames: TopFrames) -> Result<Option<Self>, AieError> {
        Ok(Self::build(graph, top_frames, false)?.0)
    }

    /// Split a design for synthesis, packaging or simulation. A separate
    /// PL graph omits AI Engine definitions and includes any ring shell.
    /// Reuse the hierarchy already inlined to find the crossings.
    pub fn split(
        graph: &TaskGraph,
        top_frames: TopFrames,
    ) -> Result<(Option<Self>, Option<TaskGraph>), AieError> {
        Self::build(graph, top_frames, true)
    }

    fn build(
        source: &TaskGraph,
        top_frames: TopFrames,
        project_pl: bool,
    ) -> Result<(Option<Self>, Option<TaskGraph>), AieError> {
        if !source
            .tasks
            .values()
            .any(|task| task.synth == SynthTarget::Aie)
        {
            return Ok((None, None));
        }
        let mut expanded = expansion(source)?;
        let kernels = instance_list(expanded.live[source.top.as_str()].kernels.0)
            .map_err(|_| AieError("too many AI Engine kernels in the task hierarchy".into()))?;
        by_fabric(source, &mut expanded)?;
        let top = expanded.body(source, &source.top)?;
        let mut builder = Builder {
            graph: source,
            top,
            declarations: PortDeclarations::default(),
            expanded: &expanded,
            top_frames,
            path: String::new(),
            source: String::new(),
            kernels,
            streams: Vec::new(),
        };
        // After inlining, only AI Engine calls remain under array scopes.
        // A PL task below the top can still request a width. Even an
        // inactive annotation enables checks on the source hierarchy.
        let mut check_widths = false;
        let mut live = expanded.live.keys().copied().peekable();
        for (name, def) in &source.tasks {
            let active = live.next_if_eq(name).is_some();
            let annotated =
                (active || !check_widths) && def.ports.iter().any(|p| p.aie_plio.is_some());
            check_widths |= annotated;
            if active && (annotated || def.synth == SynthTarget::Aie || *name == source.top) {
                builder.declarations.add(name, def);
            }
        }
        builder.visit()?;
        drop((builder.path, builder.source));
        let (kernels, mut streams) = (builder.kernels, builder.streams);
        let names = kernels
            .iter()
            .map(|(k, path)| (&k.name, path.as_ref().unwrap_or(&k.name)));
        reserve("kernel", names)?;
        let kernels = kernels.into_iter().map(|(k, _)| k).collect();
        let declared = streams.iter().filter_map(|(s, label)| match label {
            StreamLabel::Nested(path) => Some((&s.name, path)),
            StreamLabel::Top => Some((&s.name, &s.fifo)),
            StreamLabel::Mover => None,
        });
        let mut used = reserve("stream", declared)?;
        let mut private = Vec::new();
        for (i, (s, label)) in streams.iter().enumerate() {
            let name = &s.name;
            let claimed = matches!(label, StreamLabel::Mover)
                && (top.fifos.contains_key(name)
                    || builder.declarations.exact(&source.top, name).is_some()
                    || used.insert(name, name).is_some());
            if s.ring.is_none()
                && matches!(s.kind, AieStreamKind::Plio { .. })
                && (claimed || name.contains("__"))
            {
                private.push(i);
            }
        }
        drop(used);
        if !private.is_empty() {
            let reserved = top
                .fifos
                .keys()
                .chain(top.ports.iter().map(|port| &port.name))
                .chain(streams.iter().map(|(s, _)| &s.name))
                .map(|name| rtl_identifier(name));
            // Letter padding avoids both Vivado's forbidden double underscore
            // and the numbered lane of a public array called `tapa_mover`.
            let prefix = private_prefix_with("tapa_mover_s", 'x', reserved);
            for index in private {
                let (stream, label) = &mut streams[index];
                stream.name = format!("{prefix}{index}");
                // Ordinary crossings retain their source FIFO until projection.
                if matches!(label, StreamLabel::Mover) {
                    stream.fifo.clone_from(&stream.name);
                }
            }
        }
        let mut partition = Self {
            kernels,
            streams: streams.into_iter().map(|(s, _)| s).collect(),
            run_forever: expanded.run_forever,
            pl_less: top.synth == SynthTarget::Aie,
        };
        partition.assign_locations(source)?;
        if check_widths {
            partition.assign_plio_widths(source, &expanded, &builder.declarations)?;
        }
        partition.check_top_frames(&source.top)?;
        drop(builder.declarations);
        partition.mark_cycles(source, top)?;
        let pl = (project_pl && !partition.graph_only())
            .then(|| partition.project(source, expanded))
            .transpose()?;
        // A zero-repeat invoke retains a definition, but instantiates no
        // kernel. Still validate explicit pin requests and project the PL.
        let runs_on_array = partition.pl_less || !partition.kernels.is_empty();
        Ok((runs_on_array.then_some(partition), pl))
    }

    /// The source-order schedule used by both hybrid cosimulation and the
    /// AI Engine simulators. The first entry describes the top body.
    pub fn host_tasks(&self, graph: &TaskGraph) -> Result<Vec<HostTask>, AieError> {
        let mut memories = self.host_memories()?;
        let expanded = expansion(graph)?;
        let mut tasks = instance_list(expanded.live[graph.top.as_str()].host_entries.0)
            .map_err(|_| AieError("too many calls in the AI Engine host plan".into()))?;
        // A memory-only host plan never looks up a stream binding.
        let plios = std::cell::LazyCell::new(|| self.data_plios().collect());
        let top = task(graph, &graph.top)?;
        let bound = bound_plios(top, || &plios);
        let mut scope = String::new();
        let mut kernel = String::new();
        // Keep both spellings of the path through the last retained scope.
        // A mixed scope joins the next retained name before sanitization.
        let root = (0, IdentifierPrefix::default());
        visit_instances(
            host_calls(&mut tasks, &graph.top, top, String::new())?,
            (None, 0, root, None),
            |(owner, end, prefix, bindings), (name, index, call)| {
                scope.truncate(*end);
                let (start, parent) = *prefix;
                let def = task(graph, name)?;
                let local = || call.canonical_name(name, index);
                let crossing = |arg: &Arg| bound(arg, *owner, &scope, bindings.as_ref());
                let body = &expanded.live[name];
                if body.host_entries.0 > 1 {
                    let next = call
                        .args
                        .iter()
                        .filter(|(port, _)| def.forwards_stream(port))
                        .filter_map(|(port, arg)| crossing(arg).map(|plio| (port.as_str(), plio)))
                        .collect();
                    let local = local();
                    let inlined = body.lift.map(|_| def);
                    append_scope(&mut scope, &local);
                    let calls = host_calls(&mut tasks, name, def, local.into_owned())?;
                    let prefix = if inlined.is_some() || memories.is_empty() {
                        *prefix
                    } else {
                        // The next component starts after the separator that
                        // append_scope and the identifier each supply.
                        let next_start = scope.len() + usize::from(!scope.is_empty());
                        (next_start, parent.append(&mut kernel, &scope[start..]))
                    };
                    return Ok(Some((calls, (inlined, scope.len(), prefix, Some(next)))));
                }

                // Host slots follow formal parameter order and ascending lane
                // order. Stop a malformed wide bundle at its first missing lane.
                let mut streams = Vec::new();
                for port in def
                    .ports
                    .iter()
                    .filter(|p| p.cat.is_stream())
                    .flat_map(Port::stream_names)
                {
                    let arg = call.args.get(port.as_ref()).ok_or_else(|| {
                        AieError(format!(
                            "no binding for stream `{name}.{port}` in `{}`",
                            scoped_name(&scope, &local())
                        ))
                    })?;
                    streams.push(crossing(arg).map(|i| self.streams[i].name.clone()));
                }
                tasks.push(if def.synth == SynthTarget::Aie {
                    // An upper may share a name with an unrelated kernel.
                    let memories = if def.level == TaskLevel::Upper || memories.is_empty() {
                        Vec::new()
                    } else {
                        append_scope(&mut scope, &local());
                        parent.append(&mut kernel, &scope[start..]);
                        memories.remove(kernel.as_str()).unwrap_or_default()
                    };
                    HostTask::Aie { streams, memories }
                } else {
                    HostTask::Pl { streams }
                });
                Ok(None)
            },
        )?;
        if let Some((kernel, _)) = memories.first_key_value() {
            return Err(AieError(format!(
                "AI Engine memory of `{kernel}` has no host invoke"
            )));
        }
        Ok(tasks)
    }

    fn host_memories(&self) -> Result<BTreeMap<&str, Vec<MemoryCrossing>>, AieError> {
        let mut memories = BTreeMap::<_, Vec<_>>::new();
        for (kernel, param, _, memory) in self.memories() {
            let [read_requests, read_data, write_requests, write_responses] =
                memory.pins().map(|channel| {
                    channel
                        .map(|(_, pin, i)| self.memory_plio(pin, i).map(|(s, _)| s.name.clone()))
                        .transpose()
                });
            memories.entry(kernel).or_default().push(MemoryCrossing {
                param: u32::try_from(param)
                    .map_err(|_| AieError(format!("too many parameters of `{kernel}`")))?,
                read_requests: read_requests?,
                read_data: read_data?,
                write_requests: write_requests?,
                write_responses: write_responses?,
            });
        }
        Ok(memories)
    }

    /// TAPA builds a PL kernel for this PL-less top, holding its rings
    /// ([`TopFrames::Rings`]).
    #[must_use]
    pub fn has_rings(&self) -> bool {
        self.streams.iter().any(|stream| stream.ring.is_some())
    }

    /// Only a top on the AI Engine without host rings has no PL kernel.
    #[must_use]
    pub fn graph_only(&self) -> bool {
        self.pl_less && !self.has_rings()
    }

    /// The PL half of `graph`, the design `tapa synth` builds as RTL: the AI
    /// Engine tasks and their instances are gone, a net the top declares is
    /// gone, and every PLIO becomes a top-level stream port carrying
    /// `aie_plio`. A lifted FIFO keeps its graph name if it already projects
    /// to the AXIS identifier. Otherwise the PL graph uses the PLIO name.
    /// `v++` connects that AXIS interface to the corresponding PLIO.
    /// The projected top must keep a scalar or memory argument: only those
    /// carry the `s_axi_control` interface, and a stream-only top packages
    /// as `ap_ctrl_none`, which XRT can neither start nor wait on.
    pub fn pl_projection(&self, graph: &TaskGraph) -> Result<TaskGraph, AieError> {
        let mut expanded = expansion(graph)?;
        by_fabric(graph, &mut expanded)?;
        self.project(graph, expanded)
    }

    fn project(&self, source: &TaskGraph, expanded: Expansion<'_>) -> Result<TaskGraph, AieError> {
        // A PL-less top with rings is itself the PL kernel: its HLS stub, a
        // shell around the rings (see `TopFrames::Rings`).
        let rings = self.has_rings();
        let original = &source.tasks[&source.top];
        let pl = |task: &Task| task.synth != SynthTarget::Aie;
        if !rings && !pl(original) {
            return Err(AieError(format!(
                "the task graph has no task `{}`",
                source.top
            )));
        }
        let on_pl = |name: &str| source.tasks.get(name).is_some_and(pl);
        let mut tasks = expanded.owners;
        let mut top = if let Some(mut top) = tasks.remove(&source.top) {
            top.tasks.retain(|child, _| on_pl(child));
            top.fifos.retain(|_, fifo| pl_end(source, fifo).is_some());
            top
        } else {
            // From a borrowed top, copy only surviving PL calls and nets.
            let mut top = original.clone_interface();
            for (child, calls) in original.call_groups() {
                if on_pl(child) {
                    top.tasks.insert(child.clone(), calls.clone());
                }
            }
            for (name, fifo) in &original.fifos {
                if pl_end(source, fifo).is_some() {
                    top.fifos.insert(name.clone(), fifo.clone());
                }
            }
            top
        };
        self.project_top(source, &mut top, rings)?;

        tasks.retain(|_, task| pl(task));
        for (name, scope) in expanded.live {
            if name != source.top
                && scope.lift.is_none()
                && on_pl(name)
                && !tasks.contains_key(name)
            {
                let mut task = source.tasks[name].clone();
                task.tasks.retain(|_, calls| !calls.is_empty());
                tasks.insert(name.to_owned(), task);
            }
        }
        tasks.insert(source.top.clone(), top);
        Ok(with_tasks(source, tasks))
    }

    /// Rewrite the retained PL top into the kernel used at the array boundary.
    fn project_top(&self, source: &TaskGraph, top: &mut Task, rings: bool) -> Result<(), AieError> {
        if rings {
            top.synth = SynthTarget::Hls;
            top.defines = std::mem::take(&mut top.pl_kernel_defines);
            // Assign the shell's arguments in declaration order. Ring lanes
            // can reach different leaf frames, even in the same array.
            let frames: BTreeMap<_, _> = self
                .streams
                .iter()
                .filter(|s| s.ring == Some(RingPlio::Frames))
                .map(|s| (s.fifo.as_str(), s.frame))
                .collect();
            for mut port in std::mem::take(&mut top.ports) {
                let require_slots = |kind: &str| {
                    port.ring.ok_or_else(|| {
                        AieError(format!(
                            "{kind} `{}` has no ring slots; re-run `tapa analyze`",
                            port.name
                        ))
                    })
                };
                let Some(cat) = port.cat.stream_element() else {
                    if let Some(&frame) = frames.get(port.name.as_str()) {
                        require_slots("stream")?;
                        port.frame = frame;
                        port.aie_plio = None;
                    }
                    top.ports.push(port);
                    continue;
                };
                for name in port.stream_names() {
                    require_slots("stream array")?;
                    let frame = *frames.get(name.as_ref()).ok_or_else(|| {
                        AieError(format!("stream lane `{name}` has no ring binding"))
                    })?;
                    top.ports.push(Port {
                        name: name.into_owned(),
                        cat,
                        frame,
                        chan_count: None,
                        aie_plio: None,
                        ..port.clone()
                    });
                }
            }
        }
        let aliases = self.add_plios(source, top, rings)?;
        // Borrow the original PL arguments until the first conflict is known.
        // Diagnose it in kernel order, after validating any preceding movers.
        let mut memories = self.memories().peekable();
        let shared = memories.peek().and_then(|_| {
            let mut owners = BTreeMap::new();
            for ((child, ..), _, arg) in top.arguments() {
                if let Some(name) = arg.name().filter(|_| arg.cat.is_mmap_like()) {
                    owners.entry(name).or_insert(child);
                }
            }
            self.memories().find_map(|(.., mem)| {
                Some((&mem.memory, owners.get(mem.memory.as_ref())?.to_string()))
            })
        });
        for (kernel, _, port, memory) in memories {
            if let Some((_, child)) = shared.as_ref().filter(|(name, _)| *name == &memory.memory) {
                return Err(AieError(format!(
                    "the memory `{}` is bound to the async_mmap port `{port}` of the AI Engine \
                     kernel `{kernel}` and to the PL task `{child}`; nothing orders their \
                     accesses, so give each its own memory",
                    memory.memory
                )));
            }
            self.add_movers(source, top, kernel, port, memory)?;
        }
        // The same rule `kernel.xml` applies: `has_s_axi_control` exists only
        // beside a scalar or memory argument (a ring is one), never a stream.
        if !self.kernels.is_empty()
            && !top
                .ports
                .iter()
                .any(|port| port.cat.is_scalar() || port.has_base_address())
        {
            return Err(AieError(format!(
                "the top task `{}` keeps only stream ports beside the AI Engine graph; a \
                 hybrid top needs at least one scalar or memory-mapped argument so Vitis \
                 emits `ap_ctrl_hs` and XRT can start and wait on the PL kernel, not the \
                 `ap_ctrl_none` of a free-running one",
                source.top
            )));
        }
        let mut names = BTreeSet::new();
        if let Some(port) = top.ports.iter().find(|p| !names.insert(&p.name)) {
            return Err(AieError(format!(
                "the PL projection of `{}` declares port `{}` twice",
                source.top, port.name
            )));
        }
        // PLIOs and generated movers add ports beyond the source signature.
        crate::port::checked_kernel_arg_count(&top.ports, source.target).map_err(AieError)?;
        name_pl_fifos(top, aliases);
        Ok(())
    }

    /// Resolve each PLIO while both sides of every FIFO are still visible.
    /// The PL kernel exposes one AXIS port per crossing.
    fn add_plios(
        &self,
        source: &TaskGraph,
        top: &mut Task,
        rings: bool,
    ) -> Result<PinNames, AieError> {
        let mut crossings = self
            .data_plios()
            .filter_map(|(name, _)| top.fifos.get_key_value(name))
            .peekable();
        if crossings.peek().is_none() && !rings {
            return Ok(PinNames::new());
        }

        // PL calls supply crossing endpoints. Only a ring takes its
        // element type from the expanded top lane.
        let mut ports = PortDeclarations::default();
        for child in top.children() {
            ports.add(child, &source.tasks[child]);
        }
        if rings {
            ports.add(&source.top, top);
        }
        let fifos = ports.logical_fifos(&source.top, top, crossings, false);
        let mut plios = Vec::with_capacity(fifos.len());
        for stream in &self.streams {
            let AieStreamKind::Plio { input, width } = stream.kind else {
                continue;
            };
            let (name, ctype, bits) = if let Some(role) = stream.ring {
                let arg = ports.exact(&source.top, &stream.fifo).ok_or_else(|| {
                    AieError(format!("the top has no argument `{}`", stream.fifo))
                })?;
                match role {
                    RingPlio::Frames => (&stream.name, arg.ctype.clone(), arg.width),
                    RingPlio::Count => (&stream.name, "uint32_t".to_string(), 32),
                }
            } else {
                let Some(fifo) = fifos.get(stream.fifo.as_str()) else {
                    continue;
                };
                let end = if input { fifo.producer } else { fifo.consumer };
                let end = end.ok_or_else(|| {
                    AieError(format!(
                        "the PL side of stream `{}` is not connected",
                        stream.fifo
                    ))
                })?;
                let port = end.stream_port(&stream.fifo)?;
                (&stream.fifo, port.ctype.clone(), port.width)
            };
            let aie_bits = stream.element_bits();
            if u64::from(bits) != aie_bits {
                return Err(AieError(format!(
                    "PLIO `{name}` carries {bits}-bit elements on the PL side and {aie_bits}-bit \
                     elements on the AI Engine side"
                )));
            }
            // Build full ports directly in the top once the indexes are gone.
            let make_port = move || plio_port(name.clone(), input, ctype, bits, width);
            plios.push((stream, make_port));
        }
        drop((fifos, ports));
        let mut aliases = BTreeMap::new();
        top.ports.reserve(plios.len());
        for (stream, make_port) in plios {
            let port = make_port();
            if stream.ring.is_some() {
                top.fifos.remove(&stream.fifo);
            } else if let Some(fifo) = top.fifos.get_mut(&stream.fifo) {
                if !matches_array_name(&stream.fifo, &stream.name) {
                    aliases.insert(stream.fifo.clone(), stream.name.clone());
                }
                fifo.depth = None;
                if port.cat.is_output_stream() {
                    fifo.consumed_by = None;
                } else {
                    fifo.produced_by = None;
                }
            }
            top.ports.push(port);
        }
        Ok(aliases)
    }

    /// Memory ports in kernel and parameter order, shared by PL and host lowering.
    fn memories(&self) -> impl Iterator<Item = (&str, usize, &str, &AieMemoryPort)> {
        self.kernels.iter().flat_map(|kernel| {
            let ports = kernel.ports.iter().enumerate();
            ports.filter_map(move |(i, port)| {
                let AiePortKind::Memory(memory) = &port.kind else {
                    return None;
                };
                Some((kernel.name.as_str(), i, port.name.as_str(), memory))
            })
        })
    }

    /// A mover channel and its PLIO beat width in the graph.
    fn memory_plio(&self, pin: MoverPort, index: usize) -> Result<(&AieStream, u32), AieError> {
        let stream = self
            .streams
            .get(index)
            .ok_or_else(|| AieError(format!("no AI Engine memory stream at index {index}")))?;
        let AieStreamKind::Plio { input, width } = stream.kind else {
            return Err(AieError(format!(
                "AI Engine memory stream `{}` must be a PLIO",
                stream.name
            )));
        };
        if input != pin.cat.is_output_stream()
            || !PLIO_WIDTHS.contains(&width)
            || !stream
                .words
                .checked_mul(u32::BITS)
                .is_some_and(valid_memory_width)
        {
            return Err(AieError(format!(
                "AI Engine memory stream `{}` is incompatible with mover port `{}`",
                stream.name, pin.name
            )));
        }
        Ok((stream, width))
    }

    /// The PL movers of one kernel's `async_mmap` port, invoked by the top
    /// on the port's memory, and the top's AXIS ports for its channels.
    fn add_movers(
        &self,
        graph: &TaskGraph,
        top: &mut Task,
        kernel: &str,
        port: &str,
        memory: &AieMemoryPort,
    ) -> Result<(), AieError> {
        let [read, data, write, responses] = memory.pins();
        for (direction, requests, reply) in [("reads", read, data), ("writes", write, responses)] {
            let Some((mover_name, ..)) = requests else {
                continue;
            };
            let calls = top.tasks.entry(mover_name.to_owned()).or_default();
            let endpoint = EndpointRef(
                mover_name.to_owned(),
                EndpointRef::checked_index(mover_name, calls.len()).map_err(AieError)?,
            );
            let mem = Arg::named(memory.memory.as_ref(), MEM.cat);
            let mut args = BTreeMap::from([(MEM.name.into(), mem)]);
            for (_, pin, index) in [requests, reply].into_iter().flatten() {
                let (stream, width) = self.memory_plio(pin, index)?;
                let pl_port = pin.resolve(graph, mover_name, stream.words * u32::BITS)?;
                let input = pl_port.cat.is_output_stream();
                let name = &stream.name;
                top.ports.push(plio_port(
                    name.to_owned(),
                    input,
                    pl_port.ctype.clone(),
                    pl_port.width,
                    width,
                ));
                args.insert(pl_port.name.clone(), Arg::named(name, pl_port.cat));
                // Codegen gives the port its AXIS interface through an
                // external FIFO, as for any PLIO of the projection.
                top.fifos.insert(
                    name.to_owned(),
                    InterconnectDefinition {
                        depth: None,
                        produced_by: input.then(|| endpoint.clone()),
                        consumed_by: (!input).then(|| endpoint.clone()),
                    },
                );
            }
            calls.push(TaskInstance {
                name: Some(sanitize_identifier_name(&format!(
                    "{kernel}__{port}_{direction}"
                ))),
                args,
                step: 0,
                position: 0,
            });
        }
        Ok(())
    }

    /// The host moves whole frames and counts output frames once every
    /// kernel returns, so none may run forever with a stream argument.
    fn check_top_frames(&self, top: &str) -> Result<(), AieError> {
        for stream in self.streams.iter().filter(|s| s.is_top_frame()) {
            if stream.frame.is_none() {
                return Err(AieError(format!(
                    "the stream argument `{}` of the top task `{top}` reaches a stream port of \
                     an AI Engine task; with no task on the PL, the top's stream arguments \
                     move whole frames (over GMIO, or through rings where only PL drives the \
                     graph), so bind it to a frame port (`tapa::iframes`, `tapa::oframes`, or \
                     `[[tapa::frame(N)]]`)",
                    stream.fifo
                )));
            }
            if self.run_forever {
                return Err(AieError(format!(
                    "the top task `{top}` has no task on the PL and invokes an AI Engine task \
                     detached; the host learns how many frames a run wrote when every kernel \
                     returns, so invoke each task joined"
                )));
            }
        }
        Ok(())
    }

    /// Match each pin to one occurrence in partition order. A parent's
    /// local invocation indices repeat whenever the parent itself repeats.
    fn assign_locations(&mut self, graph: &TaskGraph) -> Result<(), AieError> {
        let mut pinned: BTreeMap<_, Vec<_>> = graph
            .tasks
            .iter()
            .filter(|(_, task)| !task.aie_location.is_empty())
            .map(|(name, _)| (name, Vec::new()))
            .collect();
        if pinned.is_empty() {
            return Ok(());
        }
        for kernel in &mut self.kernels {
            if let Some(locations) = pinned.get_mut(&kernel.task) {
                locations.push(&mut kernel.location);
            }
        }
        for (name, mut locations) in pinned {
            let instances = locations.len();
            for pin in &graph.tasks[name].aie_location {
                let (col, row) = (pin.col, pin.row);
                let index = match pin.instance {
                    Some(i) => i,
                    None if instances == 1 => 0,
                    None if instances == 0 => {
                        return Err(AieError(format!(
                            "`--aie-location {name}:{col},{row}` names a task with no \
                             kernel instances"
                        )));
                    }
                    None => {
                        return Err(AieError(format!(
                            "`--aie-location {name}:{col},{row}` names no instance, but the task \
                             has {instances}; add the instance index as a third number"
                        )));
                    }
                };
                let Some(location) = locations.get_mut(index as usize) else {
                    return Err(AieError(format!(
                        "`--aie-location {name}:{col},{row},{index}` names instance {index}, \
                         but the task has {instances}"
                    )));
                };
                let tile = AieTile { column: col, row };
                let previous = location.get_or_insert(tile);
                if *previous != tile {
                    return Err(AieError(format!(
                        "instance {index} of the AI Engine task `{name}` is pinned to both \
                         ({}, {}) and ({col}, {row})",
                        previous.column, previous.row
                    )));
                }
            }
        }
        let mut tiles = BTreeMap::new();
        for kernel in &self.kernels {
            if let Some(tile) = kernel.location {
                if let Some(other) = tiles.insert(tile, &kernel.name) {
                    return Err(AieError(format!(
                        "the AI Engine kernels `{other}` and `{}` are both pinned to tile \
                         ({}, {})",
                        kernel.name, tile.column, tile.row
                    )));
                }
            }
        }
        Ok(())
    }

    /// Only data PLIOs inherit a stream binding. Ring counts share
    /// the FIFO of the frames they count.
    fn data_plios(&self) -> impl Iterator<Item = (&str, usize)> {
        self.streams.iter().enumerate().filter_map(|(i, s)| {
            (matches!(s.kind, AieStreamKind::Plio { .. }) && s.ring != Some(RingPlio::Count))
                .then_some((s.fifo.as_str(), i))
        })
    }

    /// Follow each crossing through its original stream bindings. A mixed
    /// upper may carry a request even though inlining removed its ports.
    fn assign_plio_widths<'g>(
        &mut self,
        graph: &'g TaskGraph,
        expanded: &Expansion<'_>,
        declarations: &PortDeclarations<'_>,
    ) -> Result<(), AieError> {
        let mut requests = BTreeMap::new();
        let mut request = |index: usize, source: Option<(&'g str, &'g str)>| {
            let fifo = self.streams[index].fifo.as_str();
            let top = (graph.top.as_str(), fifo);
            let (task, port) = source.unwrap_or(top);
            let Some(bits) = declarations
                .port(task, port)
                .map_or(Ok(None), |p| p.requested_plio(task, port))?
            else {
                return Ok(());
            };
            if let Some((old, previous)) = requests.insert(index, (bits, source)) {
                if old != bits {
                    let (parent, name) = previous.unwrap_or(top);
                    return Err(AieError(format!(
                        "stream `{fifo}` has conflicting PLIO widths of {old} for \
                         `{parent}.{name}` and {bits} for `{task}.{port}`"
                    )));
                }
            }
            Ok(())
        };
        let mut plios = BTreeMap::new();
        for (fifo, plio) in self.data_plios() {
            request(plio, None)?;
            plios.insert(fifo, plio);
        }
        let top = task(graph, &graph.top)?;
        let bound = bound_plios(top, || &plios);
        let mut path = String::new();
        visit_instances(
            top.invocations(),
            (0, None, None),
            |(end, owner, bindings), (child, index, instance)| {
                path.truncate(*end);
                let def = task(graph, child)?;
                let mut next = BTreeMap::new();
                for (port, arg) in &instance.args {
                    let Some(i) = bound(arg, *owner, &path, bindings.as_ref()) else {
                        continue;
                    };
                    let dir = arg.cat.is_input_stream();
                    if matches!(self.streams[i].kind, AieStreamKind::Plio { input, .. } if input == dir)
                    {
                        request(i, Some((child, port.as_str())))?;
                        if def.level == TaskLevel::Upper && def.forwards_stream(port) {
                            next.insert(port.as_str(), i);
                        }
                    }
                }
                // Only a forwarded crossing or a lifted local FIFO can
                // contribute another width request below this call.
                let body = &expanded.live[child];
                let local = body.lift.filter(|l| l.fifos).map(|_| def);
                if local.is_none() && next.is_empty() {
                    return Ok(None);
                }
                let name = instance.canonical_name(child, index);
                append_scope(&mut path, &name);
                Ok(Some((def.invocations(), (path.len(), local, Some(next)))))
            },
        )?;
        drop(bound);
        for (index, (bits, _)) in requests {
            if let AieStreamKind::Plio { width, .. } = &mut self.streams[index].kind {
                *width = bits;
            }
        }
        Ok(())
    }

    /// Resolve kernel ownership in port and lane order. An external
    /// interface has only one kernel end.
    pub fn stream_endpoints(&self) -> Result<Vec<StreamEndpoints>, AieError> {
        let mut ends = vec![StreamEndpoints::default(); self.streams.len()];
        for (k, kernel) in self.kernels.iter().enumerate() {
            let mut bind = |i: usize, input, role| {
                let Some((src, dst)) = ends.get_mut(i) else {
                    return Err(AieError(format!(
                        "AI Engine kernel `{}` refers to unknown stream {i}",
                        kernel.name
                    )));
                };
                let (slot, side) = if input {
                    (dst, "consumers")
                } else {
                    (src, "producers")
                };
                let stream = &self.streams[i];
                let interface_claims_side = matches!(
                    stream.kind,
                    AieStreamKind::Plio { input: feeds, .. } | AieStreamKind::Gmio { input: feeds }
                        if feeds != input
                );
                if interface_claims_side || slot.replace((k, role)).is_some() {
                    return Err(AieError(format!(
                        "AI Engine stream `{}` has two {side} at kernel `{}`",
                        stream.fifo, kernel.name
                    )));
                }
                Ok(())
            };
            for port in &kernel.ports {
                match &port.kind {
                    AiePortKind::Streams {
                        input,
                        channels,
                        frame_words,
                    } => {
                        let data = frame_words.map_or(ChannelRole::Stream, |_| ChannelRole::Frame);
                        match channels {
                            AieChannels::Single { stream, count } => {
                                bind(*stream, *input, data)?;
                                if let Some(i) = count {
                                    bind(*i, false, ChannelRole::Auxiliary)?;
                                }
                            }
                            AieChannels::Array(indices) => {
                                for &i in indices {
                                    bind(i, *input, data)?;
                                }
                            }
                        }
                    }
                    AiePortKind::Memory(m) => {
                        for (i, input) in m.channels().into_iter().flatten() {
                            bind(i, input, ChannelRole::Auxiliary)?;
                        }
                    }
                    AiePortKind::Scalar { .. } => {}
                }
            }
        }
        Ok(ends)
    }

    /// Sets [`AieKernel::ordered`] on every kernel a stream cycle runs
    /// through, by way of other kernels or the top's PL instances.
    fn mark_cycles(&mut self, graph: &TaskGraph, top: &Task) -> Result<(), AieError> {
        if self.streams.is_empty() || self.kernels.iter().all(|kernel| kernel.ordered) {
            return Ok(());
        }
        // Number PL instances after the kernels. An upper PL task is one node.
        let mut edges = vec![Vec::new(); self.kernels.len()];
        let mut pl_nodes = BTreeMap::new();
        let data = |(k, role)| (role != ChannelRole::Auxiliary).then_some(k);
        let streams = self
            .streams
            .iter()
            .zip(self.stream_endpoints()?)
            .map(|(s, (a, b))| (top.fifos.get(&s.fifo), (a.and_then(data), b.and_then(data))));
        // A path can run through several PL-only FIFOs between crossings.
        let local = top.fifos.values().map(|f| (Some(f), (None, None)));
        for (fifo, (producer, consumer)) in streams.chain(local) {
            let mut pl = |role| {
                let end = fifo?.endpoint(role)?;
                if graph.tasks.get(&end.0)?.synth == SynthTarget::Aie {
                    return None;
                }
                Some(*pl_nodes.entry((&end.0, end.1)).or_insert_with(|| {
                    edges.push(Vec::new());
                    edges.len() - 1
                }))
            };
            let from = producer.or_else(|| pl(EndpointRole::Producer));
            let to = consumer.or_else(|| pl(EndpointRole::Consumer));
            if let (Some(from), Some(to)) = (from, to) {
                edges[from].push(to);
            }
        }
        let cyclic = cycle_members(edges);
        for (kernel, on_cycle) in self.kernels.iter_mut().zip(cyclic) {
            kernel.ordered |= on_cycle;
        }
        Ok(())
    }
}

/// The host calls tasks in source order, including each vectorized lane.
fn host_calls<'g>(
    tasks: &mut Vec<HostTask>,
    name: &str,
    def: &'g Task,
    scope: String,
) -> Result<impl Iterator<Item = Invocation<'g>>, AieError> {
    let count = def.tasks.values().map(Vec::len).sum::<usize>();
    let invokes =
        u32::try_from(count).map_err(|_| AieError(format!("too many invokes in `{name}`")))?;
    // Source positions are a permutation of 0..count. Bound allocation by
    // actual calls and reject duplicate slots and gaps in the same pass.
    let mut calls = vec![None; count];
    for invocation in def.invocations() {
        let Some(slot @ None) = calls.get_mut(invocation.2.position as usize) else {
            return Err(AieError(format!(
                "`{name}` has invokes at the same position or a gap in its invoke positions; re-run `tapa analyze`",
            )));
        };
        *slot = Some(invocation);
    }
    tasks.push(HostTask::Inline {
        name: scope,
        invokes,
    });
    Ok(calls.into_iter().flatten())
}

/// Scope stored FIFOs before lifting bindings, keeping top arguments
/// separate even when a source stream has no FIFO declaration. No
/// ordinary path can begin with a fresh first component.
fn scoped_fifos(top: &Task) -> impl Fn(&str, &str) -> String + '_ {
    let ports = std::cell::LazyCell::new(|| top.lift_conflicts(""));
    let prefix = std::cell::OnceCell::new();
    move |path, local| {
        let key = scoped_name(path, local);
        if !path.is_empty() && ports.binary_search(&key.as_str()).is_ok() {
            let prefix = prefix.get_or_init(|| {
                let calls = top
                    .invocations()
                    .map(|(name, i, call)| call.canonical_name(name, i));
                let names = ports
                    .iter()
                    .copied()
                    .chain(top.fifos.keys().map(String::as_str));
                private_prefix_with("tapafifo", 'x', calls.chain(names.map(Into::into)))
                    .into_owned()
            });
            format!("{prefix}__{key}")
        } else {
            key
        }
    }
}

type PlioBindings<'a> = BTreeMap<&'a str, usize>;

/// Only the root sees every crossing. Nested calls receive their bound
/// ports and inlined tasks can also lift their local FIFOs.
fn bound_plios<'a>(
    top: &'a Task,
    plios: impl Fn() -> &'a PlioBindings<'a> + 'a,
) -> impl Fn(&Arg, Option<&Task>, &str, Option<&PlioBindings<'_>>) -> Option<usize> + 'a {
    let scoped = scoped_fifos(top);
    move |arg, owner, path, bindings| {
        let (local, _) = arg.stream_endpoint()?;
        let plios = plios();
        if let Some(&plio) = bindings.unwrap_or(plios).get(local) {
            return Some(plio);
        }
        owner?.fifos.get(local)?.depth?;
        plios.get(scoped(path, local).as_str()).copied()
    }
}

/// One call in the compiler's host plan, in preorder.
///
/// Expand mixed bodies and AI Engine bodies with memory below them.
/// Other calls run wholly on the indicated side.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HostTask {
    /// One slot per stream channel, with the PLIO name for a crossing.
    Pl { streams: Vec<Option<String>> },
    /// The same stream slots plus memory channels served by PL movers.
    Aie {
        streams: Vec<Option<String>>,
        memories: Vec<MemoryCrossing>,
    },
    /// The local instance name and number of direct calls to expand.
    /// The root has an empty name.
    Inline { name: String, invokes: u32 },
}

/// The channels of one AI Engine `async_mmap` argument on its owning call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryCrossing {
    /// The parameter's index in the task's parameters.
    pub param: u32,
    /// The read requests, from the AI Engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_requests: Option<String>,
    /// The read data, to the AI Engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_data: Option<String>,
    /// The write requests with their data, from the AI Engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_requests: Option<String>,
    /// The write acknowledgements, to the AI Engine, when the body reads them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_responses: Option<String>,
}

/// A body without work may still pass a named argument across fabrics.
#[derive(Default, PartialEq, Eq)]
enum Body {
    #[default]
    Active,
    Forwarding,
    Empty,
}

/// An inlined invocation contributes its lifted calls and local queues.
/// A retained one contributes a single slot and lifts no queues.
#[derive(Default, Clone, Copy)]
struct Lift {
    slots: Saturating<u64>,
    fifos: bool,
}

#[derive(Default)]
struct Leaves {
    pl: bool,
    aie: bool,
    memory: bool,
    lift: Option<Lift>,
    body: Body,
    // Independent counts per invocation. One retained host call can
    // represent many kernels. Saturation exceeds any allocatable vector.
    kernels: Saturating<usize>,
    // One entry is a retained host call. A mixed scope or an AI Engine
    // upper with memory adds at least one child entry to its own.
    host_entries: Saturating<usize>,
}

#[derive(Default)]
struct Expansion<'g> {
    live: BTreeMap<&'g str, Leaves>,
    // Only owners with calls to inline differ from their source task.
    owners: BTreeMap<String, Task>,
    // AI Engine calls of rewritten owners, grouped into consecutive ranges.
    order: BTreeMap<&'g str, Vec<(&'g str, std::ops::Range<usize>)>>,
    run_forever: bool,
}

impl Expansion<'_> {
    fn body<'g>(&'g self, graph: &'g TaskGraph, name: &str) -> Result<&'g Task, AieError> {
        self.owners.get(name).map_or_else(|| task(graph, name), Ok)
    }

    /// Only retained AI Engine groups have live kernels. Filter by
    /// definition before walking replicas, including those of a PL top.
    fn calls<'g>(&'g self, name: &str, def: &'g Task) -> impl Iterator<Item = Invocation<'g>> {
        let mut order = self.order.get(name).map(|order| order.iter());
        let mut groups = def
            .call_groups()
            .filter(|(name, _)| self.live[name.as_str()].aie);
        std::iter::from_fn(move || {
            if let Some(order) = &mut order {
                let (child, range) = order.next()?;
                Some((*child, &def.tasks[*child], range.clone()))
            } else {
                let (child, calls) = groups.next()?;
                Some((child.as_str(), calls, 0..calls.len()))
            }
        })
        .flat_map(|(child, calls, range)| range.map(move |i| (child, i, &calls[i])))
    }
}

fn expansion(graph: &TaskGraph) -> Result<Expansion<'_>, AieError> {
    task(graph, &graph.top)?;
    let mut wide = Vec::new();
    let mut movers = BTreeSet::new();
    let mut expanded = Expansion::default();
    (expanded.live, _) = graph
        .summarize_over(
            [graph.top.as_str()],
            Task::children,
            None,
            |name, task, descendants: &BTreeMap<_, Leaves>| {
                movers.extend(graph.movers(task).map(|(name, _)| name));
                let aie = task.synth == SynthTarget::Aie;
                let upper = task.level == TaskLevel::Upper;
                let mut below = Leaves {
                    host_entries: Saturating(1),
                    kernels: Saturating(usize::from(!upper && aie)),
                    memory: !upper && task.ports.iter().any(|p| p.cat == ArgCategory::AsyncMmap),
                    ..Leaves::default()
                };
                // A retained AI Engine scope binds only FIFOs with an
                // endpoint. Inlining a PL scope also lifts unused locals.
                let mut empty = upper
                    && task.fifos.values().all(|fifo| {
                        (aie || fifo.depth.is_none())
                            && fifo.produced_by.is_none()
                            && fifo.consumed_by.is_none()
                    });
                let mut lift = Lift::default();
                for (key, calls) in task.call_groups() {
                    let child = descendants
                        .get(key.as_str())
                        .ok_or_else(|| crate::graph::undeclared_child(name, key))?;
                    // Inlining propagates detach to every lifted child.
                    // Only a call reaching the array affects its lifetime.
                    expanded.run_forever |= child.aie && calls.iter().any(TaskInstance::is_autorun);
                    empty =
                        empty && child.body != Body::Active && calls.iter().all(|c| c.step <= 0);
                    below.pl |= child.pl;
                    below.aie |= child.aie;
                    below.memory |= child.memory;
                    let copies = Saturating(calls.len());
                    below.kernels += child.kernels * copies;
                    below.host_entries += child.host_entries * copies;
                    let slots = child.lift.map_or(Saturating(1), |inner| {
                        lift.fifos |= inner.fifos;
                        inner.slots
                    });
                    lift.slots += slots * Saturating(calls.len() as u64);
                }
                // Check oversized totals per child after the entire hierarchy
                // is known. Each child has its own 32-bit index space.
                if lift.slots.0 > EndpointRef::MAX_INSTANCES {
                    wide.push(name);
                }
                // An empty scope still carries its invocation policy.
                if !below.aie && !below.pl {
                    below.aie = aie;
                    below.pl = !aie;
                }
                if empty && !below.pl {
                    // Forwarded scalars have already passed the hierarchy check.
                    // Inlining preserves the inner argument's category, so a
                    // lifted stream or memory can still need a top binding.
                    let forwards = !aie
                        && task.arguments().any(|((child, ..), _, arg)| {
                            let nested = descendants[child].body == Body::Forwarding;
                            arg.name().is_some() && (nested || !arg.cat.is_scalar())
                        });
                    below.body = if forwards {
                        Body::Forwarding
                    } else {
                        Body::Empty
                    };
                }
                let opposite = if aie { below.pl } else { below.aie };
                if name != graph.top && opposite {
                    lift.fifos |= task.fifos.values().any(|f| f.depth.is_some());
                    below.lift = Some(lift);
                } else if name != graph.top && !(aie && upper && below.memory) {
                    below.host_entries = Saturating(1);
                }
                Ok::<_, crate::ParseError>(below)
            },
        )
        .map_err(|error| AieError(error.to_string()))?;
    // Generated movers stay live even before PL projection instantiates them.
    for name in movers {
        expanded.live.entry(name).or_default();
    }
    for owner in wide {
        expansion_counts(graph, owner, |child, _| expanded.live[child].lift.is_some())
            .map_err(|error| AieError(error.to_string()))?;
    }
    Ok(expanded)
}

/// Rewrite only owners with inlined children. Keep each direct call at
/// its original index. The graph order across these groups selects tiles.
fn by_fabric<'g>(graph: &'g TaskGraph, expanded: &mut Expansion<'g>) -> Result<(), AieError> {
    let live = &expanded.live;
    let inline = |name: &str| live.get(name).is_some_and(|s| s.lift.is_some());
    // Lift retained calls as a group. An inlined call needs one scope per replica.
    let children = |task: &'g Task| {
        task.call_groups().flat_map(|(child, group)| {
            let lift = inline(child);
            let copies = if lift { group.len() } else { 1 };
            (0..copies).map(move |i| (child.as_str(), group, i, lift))
        })
    };
    let mut path = String::new();
    for (&name, scope) in live {
        let source = &graph.tasks[name];
        if scope.lift.is_some() || !source.children().any(|child| inline(child)) {
            continue;
        }
        let mut owner = source.clone_interface();
        let mut order = Vec::new();
        for (child, calls) in source.call_groups().filter(|(child, _)| !inline(child)) {
            owner.tasks.insert(child.clone(), calls.clone());
        }
        let scoped = scoped_fifos(source);
        let resolve = lift_fifos(source, &mut owner.fifos, "", true, &scoped)
            .map_err(|e| AieError(e.to_string()))?;
        let args = Vec::<(&str, Arg)>::new();
        let root = (name, 0, 0, false, resolve, args);
        visit_instances(
            children(source),
            root,
            |(parent, end, position, detached, resolve, bindings), (child, group, index, lift)| {
                let direct = *parent == name;
                if index == 0 && (!direct || lift) {
                    if let Some(call) = group.iter().find(|call| call.step > 0) {
                        return Err(AieError(format!(
                            "`{child}` is invoked sequentially (step {}) in `{parent}`. \
                             A mixed PL and AI Engine task is inlined, so invoke it and \
                             its children joined or detached",
                            call.step
                        )));
                    }
                }
                path.truncate(*end);
                let global = |name: &str| resolve(&path, name);
                if lift {
                    if live[child].body == Body::Empty {
                        return Ok(None);
                    }
                    let call = &group[index];
                    let def = &graph.tasks[child];
                    let args = scoped_args(call, global, bindings);
                    append_scope(&mut path, &call.canonical_name(child, index));
                    let resolve = lift_fifos(def, &mut owner.fifos, &path, false, &scoped)
                        .map_err(|e| AieError(e.to_string()))?;
                    let position = if direct { call.position } else { *position };
                    let detached = *detached || call.is_autorun();
                    let next = (child, path.len(), position, detached, resolve, args);
                    return Ok(Some((children(def), next)));
                }
                let mut start = 0;
                if !direct {
                    let lifted = owner.tasks.entry(child.to_owned()).or_default();
                    start = lifted.len();
                    lifted.extend(group.iter().enumerate().map(|(i, inner)| TaskInstance {
                        name: Some(scoped_name(&path, &inner.canonical_name(child, i))),
                        args: scoped_args(inner, global, bindings),
                        step: if *detached { -1 } else { inner.step },
                        position: *position,
                    }));
                }
                if live.get(child).is_some_and(|body| body.aie) {
                    order.push((child, start..start + group.len()));
                }
                Ok(None)
            },
        )?;
        backfill_endpoints(&mut owner);
        expanded.order.insert(name, order);
        expanded.owners.insert(name.to_owned(), owner);
    }
    Ok(())
}

/// Gabow's walk finds strongly connected components using only outgoing
/// edges. A back edge joins newer candidate roots to the older component.
/// Only a self-loop or a component with multiple members forms a cycle.
fn cycle_members(mut edges: Vec<Vec<usize>>) -> Vec<bool> {
    let mut cyclic = vec![false; edges.len()];
    let mut position = vec![None; edges.len()];
    let mut path = Vec::new();
    let mut roots = Vec::new();
    let mut stack = Vec::new();
    for start in 0..edges.len() {
        stack.push(start);
        while let Some(&node) = stack.last() {
            if position[node].is_none() {
                position[node] = Some(path.len());
                roots.push(path.len());
                path.push(node);
            }
            // Consume edges in place. Only the active calls need a stack slot.
            if let Some(child) = edges[node].pop() {
                if let Some(index) = position[child] {
                    cyclic[node] |= child == node;
                    while roots.last().is_some_and(|&root| root > index) {
                        roots.pop();
                    }
                } else {
                    stack.push(child);
                }
                continue;
            }
            stack.pop();
            if let Some(root) = roots.pop_if(|r| Some(*r) == position[node]) {
                let cycle = path.len() > root + 1;
                for member in path.drain(root..) {
                    cyclic[member] |= cycle;
                    // Finished nodes lie beyond every active root.
                    position[member] = Some(edges.len());
                }
            }
        }
    }
    cyclic
}

fn task<'g>(graph: &'g TaskGraph, name: &str) -> Result<&'g Task, AieError> {
    graph
        .tasks
        .get(name)
        .ok_or_else(|| AieError(format!("the task graph has no task `{name}`")))
}

/// An external or unresolved end stays on the PL side. Only a FIFO
/// whose two ends run on the array is internal to the AI Engine graph.
fn pl_end(graph: &TaskGraph, fifo: &InterconnectDefinition) -> Option<EndpointRole> {
    [EndpointRole::Producer, EndpointRole::Consumer]
        .into_iter()
        .find(|&role| {
            fifo.endpoint(role)
                .and_then(|end| graph.tasks.get(&end.0))
                .is_none_or(|task| task.synth != SynthTarget::Aie)
        })
}

type PinNames = BTreeMap<String, String>;

/// Resolve lifted crossings after the movers join. Keep source bindings
/// for ambiguous public pins, including depthless FIFOs without ports.
fn name_pl_fifos(top: &mut Task, mut aliases: PinNames) {
    use crate::port::{channel_index, sanitize_array_name};
    if aliases.is_empty() {
        return;
    }
    let mut ports = BTreeMap::new();
    for p in &top.ports {
        let count = ports.entry(sanitize_array_name(&p.name)).or_insert(0);
        *count = (*count).max(p.chan_count.unwrap_or(0));
    }
    for (name, fifo) in &top.fifos {
        if fifo.depth.is_none() {
            ports.entry(sanitize_array_name(name)).or_insert(0);
        }
    }
    for pin in aliases.values() {
        let lane = pin.rsplit_once('_').is_some_and(|(base, digits)| {
            channel_index(digits).is_some_and(|i| i < ports.get(base).copied().unwrap_or(0))
        });
        if lane || pin != rtl_identifier(pin).as_ref() || ports.insert(pin.clone(), 0).is_some() {
            return;
        }
    }
    for port in &mut top.ports {
        if let Some(pin) = aliases.get(&port.name) {
            port.name.clone_from(pin);
        }
    }

    let renamed = top.local_fifos().filter(|&(_, raw)| {
        !matches_array_name(raw, &rtl_identifier(raw)) || ports.contains_key(raw)
    });
    top.assign_fifo_names(&mut aliases, renamed);
    top.rename_fifos(aliases);
}

/// Forward references to the original top argument or invoke-site constant
/// until a kernel consumes them. Streams already have a partition index.
#[derive(Clone, Copy)]
enum Binding<'g> {
    Stream(usize, Option<usize>),
    Scalar(&'g ArgSource),
    Memory(&'g str),
}

enum StreamLabel {
    Nested(String),
    Top,
    Mover,
}

/// ADF declares one kernel member and source file per kernel name, and
/// one connection per stream name. Their prefixes are distinct.
/// Only keep a separate diagnostic path when the item lacks its source spelling.
fn reserve<'a>(
    kind: &str,
    names: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<HashMap<&'a String, &'a String>, AieError> {
    let mut used = HashMap::with_capacity(names.size_hint().1.unwrap_or(0));
    for (name, source) in names {
        if let Some(previous) = used.insert(name, source) {
            return Err(AieError(format!(
                "AI Engine {kind}s `{previous}` and `{source}` both produce identifier `{name}`"
            )));
        }
    }
    Ok(used)
}

#[derive(Default)]
struct Scope<'g> {
    task: &'g str,
    prefix: IdentifierPrefix,
    source_end: usize,
    arguments: Vec<(&'g str, Binding<'g>)>,
    local: BTreeMap<&'g str, Binding<'g>>,
}

impl<'g> Scope<'g> {
    fn get(&self, key: &str) -> Option<&Binding<'g>> {
        argument(&self.arguments, key)
    }
}

struct Builder<'g> {
    graph: &'g TaskGraph,
    top: &'g Task,
    declarations: PortDeclarations<'g>,
    expanded: &'g Expansion<'g>,
    top_frames: TopFrames,
    // Retain only the active paths. Nested scopes remember where each
    // prefix ends, so even a deep hierarchy needs one copy of its names.
    path: String,
    source: String,
    kernels: Vec<(AieKernel, Option<String>)>,
    streams: Vec<(AieStream, StreamLabel)>,
}

impl<'g> Builder<'g> {
    /// Resolve a single invoke argument. Inside an upper task all names
    /// already have bindings. Top-level streams get indices on first use.
    fn binding(
        &mut self,
        scope: &mut Scope<'g>,
        child: &str,
        port: &str,
        arg: &'g Arg,
    ) -> Result<Binding<'g>, AieError> {
        let Some(name) = arg.name() else {
            return Ok(Binding::Scalar(&arg.arg));
        };
        let parent = scope.task;
        if parent != self.graph.top {
            if let Some(&stream) = scope.local.get(name).filter(|_| arg.cat.is_stream()) {
                return Ok(stream);
            }
            return scope.get(name).copied().ok_or_else(|| {
                AieError(format!(
                    "`{name}` bound to `{child}.{port}` in the AI Engine task \
                     `{parent}` is neither a stream it declares nor one of its ports"
                ))
            });
        }
        if arg.cat.is_scalar() {
            return Ok(Binding::Scalar(&arg.arg));
        }
        if arg.cat.is_stream() {
            use std::collections::btree_map::Entry;
            return Ok(match scope.local.entry(name) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => *entry.insert(self.top_stream(child, port, name)?),
            });
        }
        // An upper task's `mmap` reaches each of its tasks as their own
        // `async_mmap`, as on the PL.
        if arg.cat.is_mmap_like()
            && self
                .declarations
                .port(parent, name)
                .is_some_and(|p| p.cat.is_mmap_like())
        {
            return Ok(Binding::Memory(name));
        }
        Err(AieError(format!(
            "port `{port}` of the AI Engine task `{child}` is bound to the memory `{name}`; \
             an AI Engine task reaches memory only through a `tapa::async_mmap<T>&` port \
             (or an upper task's `tapa::mmap<T>`) bound to a memory argument of the top"
        )))
    }

    /// A FIFO at the top can cross fabrics. An external stream of a
    /// PL-less top carries frames over GMIO or a ring.
    fn top_stream(&mut self, child: &str, port: &str, name: &str) -> Result<Binding<'g>, AieError> {
        let graph = self.graph;
        let top = self.top;
        let fifo = top.fifos.get(name).filter(|fifo| fifo.depth.is_some());
        let external = self
            .declarations
            .port(&graph.top, name)
            .filter(|p| p.cat.is_stream() && top.synth == SynthTarget::Aie);
        if fifo.is_none() && external.is_none() {
            return Err(AieError(format!(
                "port `{port}` of the AI Engine task `{child}` is bound to the top \
                 task's port `{name}`; connect an AI Engine task to the PL through a \
                 stream the top declares"
            )));
        }
        let aie_port = self
            .declarations
            .port(child, port)
            .ok_or_else(|| AieError(format!("the task `{child}` has no port `{port}`")))?;
        let words = aie_port.aie_transfer_words(child)?;
        let frame = aie_port.frame;
        let kind = if let Some(fifo) = fifo {
            match pl_end(graph, fifo) {
                Some(role) => AieStreamKind::plio(role == EndpointRole::Producer, words),
                None => AieStreamKind::net(name, fifo.depth, words)?,
            }
        } else {
            let input = external.is_some_and(|p| p.cat.is_input_stream());
            match self.top_frames {
                TopFrames::Gmio => AieStreamKind::Gmio { input },
                TopFrames::Rings => return Ok(self.push_ring(name, words, frame, input)),
            }
        };
        let pin = sanitize_identifier_name(name);
        let id = self.push_stream(pin, name, words, frame, kind, StreamLabel::Top);
        Ok(Binding::Stream(id, None))
    }

    /// The PLIO channels of a leaf's `async_mmap` port, one set per
    /// direction its body uses, named after the kernel and the port.
    fn memory_port(
        &mut self,
        task_name: &str,
        prefix: IdentifierPrefix,
        port: &Port,
        memory: &str,
    ) -> Result<AieMemoryPort, AieError> {
        let movers = port.aie_movers.as_deref().ok_or_else(|| {
            AieError(format!(
                "the async_mmap port `{}` of the AI Engine task `{task_name}` names no PL \
                 movers; re-run `tapa analyze` with this version of TAPA",
                port.name
            ))
        })?;
        port.aie_transfer_words(task_name)?;
        let graph = self.graph;
        for mover in movers.names() {
            MEM.resolve(graph, mover, port.width)?;
        }
        let memory = AieMemoryPort {
            memory: memory.into(),
            first_stream: self.streams.len(),
            movers: movers.clone(),
            // A third port must serve acknowledgements even if misnamed.
            write_responses: movers
                .writes
                .as_deref()
                .is_some_and(|name| graph.tasks[name].ports.len() == 3),
        };
        // A `tapa::burst` request is two `int64_t` values. The shared
        // write channel transfers both requests and data in whole beats.
        let burst = 2 * i64::BITS;
        let widths = [burst, port.width, burst.min(port.width), u32::BITS];
        prefix.append(&mut self.path, &port.name);
        let labels = AieMemoryPort::CHANNEL_NAMES;
        for ((pin, channel), bits) in memory.pins().into_iter().zip(labels).zip(widths) {
            let Some((mover, pin, _)) = pin else {
                continue;
            };
            let pl = pin.resolve(graph, mover, bits)?;
            let name = [self.path.as_str(), "_", channel].concat();
            let words = pl.width / u32::BITS;
            let kind = AieStreamKind::plio(pl.cat.is_output_stream(), words);
            self.push_stream(name.clone(), name, words, None, kind, StreamLabel::Mover);
        }
        Ok(memory)
    }

    fn push_stream(
        &mut self,
        name: String,
        fifo: impl Into<String>,
        words: u32,
        frame: Option<u32>,
        kind: AieStreamKind,
        source: StreamLabel,
    ) -> usize {
        let fifo = fifo.into();
        let stream = AieStream {
            name,
            fifo,
            words,
            frame,
            kind,
            ring: None,
        };
        self.streams.push((stream, source));
        self.streams.len() - 1
    }

    /// An output ring also needs a count stream.
    fn push_ring(
        &mut self,
        name: &str,
        words: u32,
        frame: Option<u32>,
        input: bool,
    ) -> Binding<'g> {
        let mut push = |plio, words, frame, role| {
            let kind = AieStreamKind::plio(input, words);
            let index = self.push_stream(plio, name, words, frame, kind, StreamLabel::Top);
            self.streams[index].0.ring = Some(role);
            index
        };
        let frames = push(ring_plio(name), words, frame, RingPlio::Frames);
        let count = (!input).then(|| push(ring_count_plio(name), 1, None, RingPlio::Count));
        Binding::Stream(frames, count)
    }

    /// Select the AI Engine definitions before visiting their replicas.
    fn visit(&mut self) -> Result<(), AieError> {
        let root = Scope {
            task: &self.graph.top,
            ..Scope::default()
        };
        // A kernel consumes the arguments immediately. Only an upper
        // call needs to retain them while its children are visited.
        let mut scope = Scope::default();
        let calls = self.expanded.calls(&self.graph.top, self.top);
        visit_instances(calls, root, |parent, (child, index, instance)| {
            let step = instance.step;
            if step > 0 {
                return Err(AieError(format!(
                    "the AI Engine task `{child}` is invoked sequentially (step {step}); \
                     AI Engine kernels run concurrently, so invoke it joined or detached"
                )));
            }
            self.source.truncate(parent.source_end);
            let bindings = &mut scope.arguments;
            bindings.clear();
            bindings.reserve_exact(instance.args.len());
            for (port, arg) in &instance.args {
                bindings.push((port.as_str(), self.binding(parent, child, port, arg)?));
            }
            let def = self.expanded.body(self.graph, child)?;
            if def.level == TaskLevel::Upper && self.expanded.live[child].body != Body::Active {
                return Ok(None);
            }
            let name = instance.canonical_name(child, index);
            scope.prefix = parent.prefix.append(&mut self.path, &name);
            if !self.source.is_empty() {
                self.source.push('/');
            }
            self.source.push_str(&name);
            scope.task = child;
            scope.source_end = self.source.len();
            if def.level == TaskLevel::Lower {
                let kernel = self.kernel(def, &scope)?;
                let source = (self.source != kernel.name).then(|| self.source.clone());
                self.kernels.push((kernel, source));
                Ok(None)
            } else {
                self.bind_nets(def, &mut scope)?;
                let calls = self.expanded.calls(child, def);
                Ok(Some((calls, std::mem::take(&mut scope))))
            }
        })
    }

    /// A declared FIFO shadows a forwarded port. A depthless endpoint
    /// on the port itself keeps the binding from its enclosing scope.
    fn bind_nets(&mut self, def: &'g Task, scope: &mut Scope<'g>) -> Result<(), AieError> {
        let local = def
            .fifos
            .iter()
            .filter(|(name, fifo)| fifo.depth.is_some() || scope.get(name).is_none());
        let nets = self
            .declarations
            .logical_fifos(scope.task, def, local, false);
        for (fifo_name, fifo) in nets {
            let Some(end) = fifo.producer.or(fifo.consumer) else {
                continue;
            };
            let aie_port = end.stream_port(fifo_name)?;
            let words = aie_port.aie_transfer_words(end.invocation.0)?;
            let frame = aie_port.frame;
            scope.prefix.append(&mut self.path, fifo_name);
            let stream = self.push_stream(
                self.path.clone(),
                fifo_name,
                words,
                frame,
                AieStreamKind::net(fifo_name, fifo.stream_depth(), words)?,
                StreamLabel::Nested([self.source.as_str(), "/", fifo_name].concat()),
            );
            scope.local.insert(fifo_name, Binding::Stream(stream, None));
        }
        Ok(())
    }

    fn kernel(&mut self, def: &Task, scope: &Scope<'_>) -> Result<AieKernel, AieError> {
        let task_name = scope.task;
        let name = self.path.clone();
        let mut ports = Vec::with_capacity(def.ports.len().min(scope.arguments.len()));
        for port in &def.ports {
            let kind = if port.cat.is_stream() {
                let mut bind = |channel: &str| {
                    let Some(&Binding::Stream(index, count)) = scope.get(channel) else {
                        return Err(AieError(format!(
                            "stream port `{channel}` of the AI Engine task `{task_name}` \
                             is not bound to a stream"
                        )));
                    };
                    // A PLIO, GMIO or ring takes its frame from the leaf,
                    // even through upper tasks. Nets have two kernel ends.
                    let stream = &mut self.streams[index].0;
                    if port.frame.is_some() && !matches!(stream.kind, AieStreamKind::Net { .. }) {
                        stream.frame = port.frame;
                    }
                    Ok((index, count))
                };
                let channels = if port.stream_channels().is_some() {
                    let mut streams = Vec::new();
                    for channel in port.stream_names() {
                        streams.push(bind(&channel)?.0);
                    }
                    AieChannels::Array(streams)
                } else {
                    let (stream, count) = bind(&port.name)?;
                    AieChannels::Single { stream, count }
                };
                let words = port.aie_transfer_words(task_name)?;
                AiePortKind::Streams {
                    input: port.cat.is_input_stream(),
                    channels,
                    frame_words: frame_words(&port.name, port.frame, words)?,
                }
            } else if port.cat.is_scalar() {
                let Some(&Binding::Scalar(value)) = scope.get(&port.name) else {
                    return Err(AieError(format!(
                        "scalar port `{}` of the AI Engine task `{task_name}` is not bound to \
                         a top-task scalar or a constant",
                        port.name
                    )));
                };
                AiePortKind::Scalar {
                    ctype: port.ctype.clone(),
                    width: port.width,
                    value: value.clone(),
                }
            } else if let (ArgCategory::AsyncMmap, Some(Binding::Memory(memory))) =
                (port.cat, scope.get(&port.name))
            {
                AiePortKind::Memory(self.memory_port(task_name, scope.prefix, port, memory)?)
            } else {
                return Err(AieError(format!(
                    "the AI Engine task `{task_name}` takes the memory port `{}`; an AI Engine \
                     task reaches memory only through a `tapa::async_mmap<T>&` port (or an upper \
                     task's `tapa::mmap<T>`) bound to a memory argument of the top",
                    port.name
                )));
            };
            ports.push(AieKernelPort {
                name: port.name.clone(),
                kind,
            });
        }
        Ok(AieKernel {
            name,
            task: task_name.to_string(),
            call: def.aie_entry.as_ref().unwrap_or(&def.readable_name).clone(),
            ports,
            location: None,
            stack_bytes: def.aie_stack_bytes,
            // Treat each async_mmap as a round trip through the PL.
            ordered: self.expanded.live[task_name].memory,
        })
    }
}

/// The PL top's port carries `width` bits per element through a `plio`-bit
/// interface. A PL output is an `input` to the AI Engine.
fn plio_port(name: String, input: bool, ctype: String, width: u32, plio: u32) -> Port {
    Port {
        cat: if input {
            ArgCategory::Ostream
        } else {
            ArgCategory::Istream
        },
        name,
        ctype,
        width,
        chan_count: None,
        chan_size: None,
        frame: None,
        aie_plio: Some(plio),
        stream_depth: None,
        mmap_addr_width: None,
        aie_movers: None,
        ring: None,
    }
}

impl<'g> PortBinding<'g> {
    fn stream_port(&self, name: &str) -> Result<&'g Port, AieError> {
        self.port.ok_or_else(|| {
            AieError(format!(
                "the task `{}` has no port bound to stream `{name}`",
                self.invocation.0
            ))
        })
    }
}

#[cfg(test)]
mod tests;
