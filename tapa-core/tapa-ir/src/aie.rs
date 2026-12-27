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

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::Saturating;

use self::package::AieTile;
use crate::instance::{Arg, ArgSource, TaskInstance};
use crate::interconnect::{EndpointRef, EndpointRole, InterconnectDefinition};
use crate::port::{
    array_channel, private_prefix_with, rtl_array_name, rtl_identifier, sanitize_identifier_name,
    ArgCategory, IdentifierPrefix, Port, MAX_AXI_BEAT_BITS,
};
use crate::synth_target::SynthTarget;
use crate::task::{visit_instances, Invocation, PortDeclarations, Task, TaskLevel};
use crate::transforms::{
    append_scope, backfill_endpoints, expand, expansion_counts, instance_list, scoped_name,
    with_tasks,
};
use crate::{ring_count_plio, ring_plio, PortBinding, TaskGraph};

/// Why a task graph has no valid AI Engine partition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AieError(pub String);

/// Producer and consumer kernel indices of an AI Engine stream, respectively.
pub type StreamEndpoints = (Option<usize>, Option<usize>);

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

/// What a kernel parameter carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiePortKind {
    /// A stream port: one stream, or one per channel of an `istreams` /
    /// `ostreams` port (`plural`).
    Streams {
        input: bool,
        plural: bool,
        /// Indices into [`AiePartition::streams`].
        streams: Vec<usize>,
        /// 32-bit words per element.
        words: u32,
        /// `[[tapa::frame(N)]]` elements per frame.
        frame: Option<u32>,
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

impl AiePortKind {
    /// Record a kernel as the producer or consumer of a stream or frame.
    /// Memory channels connect to external movers.
    pub fn bind_endpoint(&self, owner: usize, (producer, consumer): &mut StreamEndpoints) {
        if let Self::Streams { input, .. } = self {
            *if *input { consumer } else { producer } = Some(owner);
        }
    }

    /// The indices into [`AiePartition::streams`] the parameter reads or
    /// writes: its stream channels, or every channel of a memory port.
    pub fn streams(&self) -> impl Iterator<Item = usize> + '_ {
        let (channels, memory) = match self {
            Self::Streams { streams, .. } => (streams.as_slice(), None),
            Self::Scalar { .. } => (&[][..], None),
            Self::Memory(memory) => (&[][..], Some(memory)),
        };
        let pins = memory.into_iter().flat_map(AieMemoryPort::pins).flatten();
        channels.iter().copied().chain(pins.map(|(_, i)| i))
    }
}

/// An AI Engine task's `async_mmap` port: the PLIO channels of each
/// direction its body uses, which PL movers serve from a memory of the top.
/// The fields of the directions index [`AiePartition::streams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieMemoryPort {
    /// The top task's memory argument the port is bound to.
    pub memory: String,
    pub reads: Option<AieMemoryReads>,
    pub writes: Option<AieMemoryWrites>,
}

/// The reads of an [`AieMemoryPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieMemoryReads {
    /// The PL task serving them.
    pub mover: String,
    /// Requests, from the AI Engine to the PL.
    pub requests: usize,
    /// Data, from the PL to the AI Engine.
    pub data: usize,
}

/// The writes of an [`AieMemoryPort`]. A kernel has two output stream ports,
/// so each write request and then its data share one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieMemoryWrites {
    /// The PL task serving them.
    pub mover: String,
    /// Requests, each followed by its data, from the AI Engine to the PL.
    pub requests: usize,
    /// Acknowledgements, from the PL to the AI Engine, when the body reads
    /// them.
    pub responses: Option<usize>,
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
    /// The stream index and whether it feeds the kernel, in argument order:
    /// read requests, read data, writes and write replies.
    #[must_use]
    pub fn channels(&self) -> [Option<(usize, bool)>; 4] {
        self.pins()
            .map(|pin| pin.map(|(pin, i)| (i, pin.cat.is_output_stream())))
    }

    fn pins(&self) -> [Option<(MoverPort, usize)>; 4] {
        let reads = self.reads.as_ref();
        let writes = self.writes.as_ref();
        [
            reads.map(|r| (REQUESTS, r.requests)),
            reads.map(|r| (DATA, r.data)),
            writes.map(|w| (REQUESTS, w.requests)),
            writes.and_then(|w| w.responses).map(|i| (RESPONSES, i)),
        ]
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
    (u32::BITS..=MAX_AXI_BEAT_BITS).contains(&bits) && bits.is_power_of_two()
}

impl AieStreamKind {
    fn plio(input: bool, words: u32) -> Self {
        Self::Plio {
            input,
            width: plio_beat(word_bits(words), MAX_PLIO_BITS).expect("whole 32-bit words"),
        }
    }

    fn net(name: &str, fifo: &InterconnectDefinition, words: u32) -> Result<Self, AieError> {
        Ok(Self::Net {
            depth_words: word_count("FIFO", name, fifo.depth.unwrap_or(0), words)?,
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

impl AieKernelPort {
    /// 32-bit words per frame, or `None` for a parameter without frames.
    pub fn frame_words(&self) -> Result<Option<u32>, AieError> {
        let AiePortKind::Streams { frame, words, .. } = self.kind else {
            return Ok(None);
        };
        frame_words(&self.name, frame, words)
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
        let expanded = expansion(source)?;
        let kernels = instance_list(expanded.live[source.top.as_str()].kernels.0)
            .map_err(|_| AieError("too many AI Engine kernels in the task hierarchy".into()))?;
        let inlined = by_fabric(source, &expanded)?;
        let projected = inlined.as_ref().unwrap_or(source);
        let top = task(projected, &source.top)?;
        let mut builder = Builder {
            graph: projected,
            top,
            declarations: PortDeclarations::default(),
            expanded: &expanded.live,
            top_frames,
            path: String::new(),
            source: String::new(),
            mover_conflicts: Vec::new(),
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
        let mut partition = Self {
            kernels: unique("kernel", builder.kernels, |k| (&k.name, &k.name))?,
            streams: unique("stream", builder.streams, |s| (&s.name, &s.fifo))?,
            run_forever: expanded.run_forever,
            pl_less: top.synth == SynthTarget::Aie,
        };
        // A generated memory PLIO must never claim a private FIFO of the
        // top. Reserve all source and ADF names before moving those PLIOs.
        if !builder.mover_conflicts.is_empty() {
            let reserved = top
                .fifos
                .keys()
                .chain(top.ports.iter().map(|port| &port.name))
                .chain(partition.streams.iter().map(|s| &s.name))
                .map(|name| rtl_identifier(name));
            // Letter padding avoids both Vivado's forbidden double underscore
            // and the numbered lane of a public array called `tapa_mover`.
            let prefix = private_prefix_with("tapa_mover_s", 'x', reserved);
            for index in builder.mover_conflicts {
                let stream = &mut partition.streams[index];
                stream.name = format!("{prefix}{index}");
                stream.fifo.clone_from(&stream.name);
            }
        }
        partition.assign_locations(source)?;
        if check_widths {
            partition.assign_plio_widths(source, &expanded, &builder.declarations)?;
        }
        partition.check_top_frames(&source.top)?;
        drop(builder.declarations);
        drop(expanded);
        partition.mark_cycles(projected, top)?;
        let pl = (project_pl && !partition.graph_only())
            .then(|| partition.project(source, inlined))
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
        let mut scope = String::new();
        let mut kernel = String::new();
        // Keep both spellings of the path through the last retained scope.
        // A mixed scope joins the next retained name before sanitization.
        let root = (0, IdentifierPrefix::default());
        let path = LiftedPath::root(&graph.top);
        visit_instances(
            host_calls(&mut tasks, &graph.top, top, String::new())?,
            (None, path, root, None),
            |(owner, path, prefix, bindings), (name, index, call)| {
                scope.truncate(path.end);
                let (start, parent) = *prefix;
                let def = task(graph, name)?;
                let local = || call.canonical_name(name, index);
                let crossing =
                    |arg: &Arg| bound_plio(arg, *owner, &scope, bindings.as_ref(), || &plios);
                let body = &expanded.live[name];
                if body.kind != ScopeKind::Retain {
                    let next = call
                        .args
                        .iter()
                        .filter_map(|(port, arg)| crossing(arg).map(|plio| (port.as_str(), plio)))
                        .collect();
                    let local = local();
                    let inlined = body.inlined().then_some(def);
                    let path = path.enter(&mut scope, name, &local, inlined.is_some());
                    let calls = host_calls(&mut tasks, name, def, local.into_owned())?;
                    let prefix = if inlined.is_some() || memories.is_empty() {
                        *prefix
                    } else {
                        // The next component starts after the separator that
                        // append_scope and the identifier each supply.
                        let next_start = scope.len() + usize::from(!scope.is_empty());
                        (next_start, parent.append(&mut kernel, &scope[start..]))
                    };
                    return Ok(Some((calls, (inlined, path, prefix, Some(next)))));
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
                        .map(|(pin, i)| self.memory_plio(pin, i).map(|(s, _)| s.name.clone()))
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
        self.project(graph, by_fabric(graph, &expansion(graph)?)?)
    }

    fn project(
        &self,
        source: &TaskGraph,
        inlined: Option<TaskGraph>,
    ) -> Result<TaskGraph, AieError> {
        let mut pl = inlined.map_or(Cow::Borrowed(source), Cow::Owned);
        // A PL-less top with rings is itself the PL kernel: its HLS stub, a
        // shell around the rings (see `TopFrames::Rings`).
        let rings = self.has_rings();
        let on_pl = |task: &Task| task.synth != SynthTarget::Aie;
        // From a borrowed graph, copy only surviving PL calls and nets.
        let mut top = match &mut pl {
            Cow::Owned(graph) => graph.tasks.remove(&graph.top).map(|mut top| {
                top.tasks
                    .retain(|child, _| graph.tasks.get(child).is_some_and(on_pl));
                top.fifos.retain(|_, fifo| pl_end(graph, fifo).is_some());
                top
            }),
            Cow::Borrowed(graph) => graph.tasks.get(&graph.top).map(|source| {
                let mut top = source.clone_interface();
                for (child, calls) in &source.tasks {
                    if graph.tasks.get(child).is_some_and(on_pl) {
                        top.tasks.insert(child.clone(), calls.clone());
                    }
                }
                for (name, fifo) in &source.fifos {
                    if pl_end(graph, fifo).is_some() {
                        top.fifos.insert(name.clone(), fifo.clone());
                    }
                }
                top
            }),
        }
        .filter(|top| rings || on_pl(top))
        .ok_or_else(|| AieError(format!("the task graph has no task `{}`", pl.top)))?;
        self.project_top(&pl, &mut top, rings)?;
        let mut pl = match pl {
            Cow::Owned(mut graph) => {
                graph.tasks.retain(|_, task| on_pl(task));
                graph
            }
            Cow::Borrowed(graph) => {
                let tasks = graph
                    .tasks
                    .iter()
                    .filter(|(name, task)| **name != graph.top && on_pl(task))
                    .map(|(name, task)| (name.clone(), task.clone()))
                    .collect();
                with_tasks(graph, tasks)
            }
        };
        pl.tasks.insert(pl.top.clone(), top);
        Ok(pl)
    }

    /// Rewrite the retained PL top into the kernel used at the array boundary.
    fn project_top(&self, pl: &TaskGraph, top: &mut Task, rings: bool) -> Result<(), AieError> {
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
                let Some(cat) = port.cat.stream_element() else {
                    if let Some(&frame) = frames.get(port.name.as_str()) {
                        port.frame = frame;
                        port.aie_plio = None;
                    }
                    top.ports.push(port);
                    continue;
                };
                if port.ring.is_none() {
                    return Err(AieError(format!(
                        "stream array `{}` has no ring slots; re-run `tapa analyze`",
                        port.name
                    )));
                }
                for name in port.stream_names() {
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
        let aliases = self.add_plios(pl, top, rings)?;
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
                Some((&mem.memory, owners.get(mem.memory.as_str())?.to_string()))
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
            self.add_movers(pl, top, kernel, port, memory)?;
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
                pl.top
            )));
        }
        let mut names = BTreeSet::new();
        if let Some(port) = top.ports.iter().find(|p| !names.insert(&p.name)) {
            return Err(AieError(format!(
                "the PL projection of `{}` declares port `{}` twice",
                pl.top, port.name
            )));
        }
        // PLIOs and generated movers add ports beyond the source signature.
        crate::port::checked_kernel_arg_count(&top.ports, pl.target).map_err(AieError)?;
        name_pl_fifos(top, aliases);
        Ok(())
    }

    /// Resolve each PLIO while both sides of every FIFO are still visible.
    /// The PL kernel exposes one AXIS port per crossing.
    fn add_plios(&self, pl: &TaskGraph, top: &mut Task, rings: bool) -> Result<PinNames, AieError> {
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
            ports.add(child, &pl.tasks[child]);
        }
        if rings {
            ports.add(&pl.top, top);
        }
        let fifos = ports.logical_fifos(&pl.top, top, crossings);
        let mut plios = Vec::with_capacity(fifos.len());
        for stream in &self.streams {
            let AieStreamKind::Plio { input, width } = stream.kind else {
                continue;
            };
            let (name, ctype, bits) = if let Some(role) = stream.ring {
                let arg = ports.exact(&pl.top, &stream.fifo).ok_or_else(|| {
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
                if stream.name != stream.fifo && array_channel(&stream.fifo).is_none() {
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
        let reads = memory
            .reads
            .as_ref()
            .map(|r| ("reads", &r.mover, [read, data]));
        let writes = memory
            .writes
            .as_ref()
            .map(|w| ("writes", &w.mover, [write, responses]));
        for (direction, mover_name, pins) in reads.into_iter().chain(writes) {
            let calls = top.tasks.entry(mover_name.clone()).or_default();
            let endpoint = EndpointRef(
                mover_name.clone(),
                EndpointRef::checked_index(mover_name, calls.len()).map_err(AieError)?,
            );
            let mut args =
                BTreeMap::from([(MEM.name.to_string(), Arg::named(&memory.memory, MEM.cat))]);
            for (pin, index) in pins.into_iter().flatten() {
                let (stream, width) = self.memory_plio(pin, index)?;
                let pl_port = pin.resolve(graph, mover_name, stream.words * u32::BITS)?;
                let input = pin.cat.is_output_stream();
                let name = &stream.name;
                top.ports.push(plio_port(
                    name.to_owned(),
                    input,
                    pl_port.ctype.clone(),
                    pl_port.width,
                    width,
                ));
                args.insert(pin.name.to_string(), Arg::named(name, pl_port.cat));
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
        let mut path = String::new();
        visit_instances(
            top.invocations(),
            (LiftedPath::root(&graph.top), None, None),
            |(scope, owner, bindings), (child, index, instance)| {
                path.truncate(scope.end);
                let def = task(graph, child)?;
                let mut next = BTreeMap::new();
                for (port, arg) in &instance.args {
                    let Some(i) = bound_plio(arg, *owner, &path, bindings.as_ref(), || &plios)
                    else {
                        continue;
                    };
                    let dir = arg.cat.is_input_stream();
                    if matches!(self.streams[i].kind, AieStreamKind::Plio { input, .. } if input == dir)
                    {
                        request(i, Some((child, port.as_str())))?;
                        if def.level == TaskLevel::Upper {
                            next.insert(port.as_str(), i);
                        }
                    }
                }
                // Only a forwarded crossing or a lifted local FIFO can
                // contribute another width request below this call.
                let body = &expanded.live[child];
                let local = body.lifts_fifos().then_some(def);
                if local.is_none() && next.is_empty() {
                    return Ok(None);
                }
                let name = instance.canonical_name(child, index);
                let scope = scope.enter(&mut path, child, &name, body.inlined());
                Ok(Some((def.invocations(), (scope, local, Some(next)))))
            },
        )?;
        for (index, (bits, _)) in requests {
            if let AieStreamKind::Plio { width, .. } = &mut self.streams[index].kind {
                *width = bits;
            }
        }
        Ok(())
    }

    /// Producer and consumer kernel indices of each stream in partition
    /// order. Only explicit stream and frame ports have kernel endpoints
    /// here. PL tasks, memory movers and host transfers are external.
    /// Every reference, including a memory channel, must name an existing stream.
    pub fn stream_endpoints(&self) -> Result<Vec<StreamEndpoints>, AieError> {
        self.stream_bindings(|ends, owner, port, _| port.bind_endpoint(owner, ends))
    }

    /// Gather one value per stream in partition order. Visit references in
    /// kernel, port and lane order, including the channels of memory ports.
    /// Each call receives the stream's accumulator, the kernel index, the
    /// port kind and the stream. An unknown stream index returns an error.
    pub fn stream_bindings<T: Default>(
        &self,
        mut bind: impl FnMut(&mut T, usize, &AiePortKind, &AieStream),
    ) -> Result<Vec<T>, AieError> {
        let mut bindings: Vec<_> = self.streams.iter().map(|_| T::default()).collect();
        for (owner, kernel) in self.kernels.iter().enumerate() {
            for port in &kernel.ports {
                for index in port.kind.streams() {
                    let stream = self.streams.get(index).ok_or_else(|| {
                        AieError(format!(
                            "AI Engine kernel `{}` refers to unknown stream {index}",
                            kernel.name
                        ))
                    })?;
                    bind(&mut bindings[index], owner, &port.kind, stream);
                }
            }
        }
        Ok(bindings)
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
        let streams = self
            .streams
            .iter()
            .zip(self.stream_endpoints()?)
            .map(|(stream, ends)| (top.fifos.get(&stream.fifo), ends));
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

/// The suffix at `start..end` is being joined within `owner`. A source
/// walk entering a body that expanded separately starts a fresh suffix,
/// even when its full path already has a prefix.
#[derive(Clone, Copy)]
struct LiftedPath<'g> {
    owner: &'g str,
    start: usize,
    end: usize,
}

impl<'g> LiftedPath<'g> {
    fn root(owner: &'g str) -> Self {
        Self {
            owner,
            start: 0,
            end: 0,
        }
    }

    fn enter(mut self, path: &mut String, child: &'g str, name: &str, inline: bool) -> Self {
        // Joining an empty mixed name at the start of a body leaves
        // its children unprefixed, just like scoped_name("", child).
        if !inline || self.start != self.end || !name.is_empty() {
            append_scope(path, name);
        }
        self.end = path.len();
        // A child earlier in name order was expanded under its own root.
        if !inline || child < self.owner {
            self.owner = child;
            self.start = self.end;
        }
        self
    }
}

/// Only the root sees every crossing. Nested calls receive their bound
/// ports and inlined tasks can also lift their local FIFOs.
fn bound_plio<'a>(
    arg: &Arg,
    owner: Option<&Task>,
    path: &str,
    bindings: Option<&BTreeMap<&str, usize>>,
    plios: impl FnOnce() -> &'a BTreeMap<&'a str, usize>,
) -> Option<usize> {
    let (local, _) = arg.stream_endpoint()?;
    let plios = plios();
    if let Some(&plio) = bindings.unwrap_or(plios).get(local) {
        return Some(plio);
    }
    owner?.fifos.get(local)?.depth?;
    plios.get(scoped_name(path, local).as_str()).copied()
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

/// Mixed scopes expand on both sides. The host also expands the top and
/// pure AI Engine scopes with memory users.
#[derive(Default, PartialEq, Eq)]
enum ScopeKind {
    #[default]
    Retain,
    // Internal FIFOs lift through consecutive inlined scopes.
    Mixed {
        lifts_fifos: bool,
    },
    HostOnly,
}

/// A body without work may still pass a named argument across fabrics.
#[derive(Default, PartialEq, Eq)]
enum Body {
    #[default]
    Active,
    Forwarding,
    Empty,
}

#[derive(Default)]
struct Leaves {
    pl: bool,
    aie: bool,
    memory: bool,
    kind: ScopeKind,
    body: Body,
    // Independent counts per invocation. One retained host call can
    // represent many kernels. Saturation exceeds any allocatable vector.
    slots: Saturating<u64>,
    kernels: Saturating<usize>,
    host_entries: Saturating<usize>,
}

impl Leaves {
    fn inlined(&self) -> bool {
        matches!(self.kind, ScopeKind::Mixed { .. })
    }

    fn lifts_fifos(&self) -> bool {
        matches!(self.kind, ScopeKind::Mixed { lifts_fifos: true })
    }
}

#[derive(Default)]
struct Expansion<'g> {
    live: BTreeMap<&'g str, Leaves>,
    rewrite: bool,
    run_forever: bool,
}

fn expansion(graph: &TaskGraph) -> Result<Expansion<'_>, AieError> {
    task(graph, &graph.top)?;
    let mut wide = Vec::new();
    let mut movers = BTreeSet::new();
    let mut expanded = Expansion::default();
    expanded.live = graph
        .summarize_over(
            [graph.top.as_str()],
            Task::children,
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
                let mut lifts_fifos = false;
                if upper {
                    for (child, calls) in &task.tasks {
                        if calls.is_empty() {
                            expanded.rewrite = true;
                            continue;
                        }
                        let Some(child) = descendants.get(child.as_str()) else {
                            empty = false;
                            continue;
                        };
                        // Inlining propagates detach to every lifted child.
                        // Only a call reaching the array affects its lifetime.
                        expanded.run_forever |=
                            child.aie && calls.iter().any(TaskInstance::is_autorun);
                        empty = empty
                            && child.body != Body::Active
                            && calls.iter().all(|c| c.step <= 0);
                        below.pl |= child.pl;
                        below.aie |= child.aie;
                        below.memory |= child.memory;
                        lifts_fifos |= child.lifts_fifos();
                        let copies = Saturating(calls.len());
                        below.kernels += child.kernels * copies;
                        below.host_entries += child.host_entries * copies;
                        below.slots += child.slots * Saturating(calls.len() as u64);
                    }
                    // Check oversized totals per child after the entire hierarchy
                    // is known. Each child has its own 32-bit index space.
                    if below.slots.0 > EndpointRef::MAX_INSTANCES {
                        wide.push(name);
                    }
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
                let mixed = (aie && below.pl) || (!aie && below.aie);
                if name != graph.top && mixed {
                    lifts_fifos |= task.fifos.values().any(|f| f.depth.is_some());
                    below.kind = ScopeKind::Mixed { lifts_fifos };
                    expanded.rewrite = true;
                } else {
                    below.slots = Saturating(1);
                    if name == graph.top || (aie && upper && below.memory) {
                        below.kind = ScopeKind::HostOnly;
                    } else {
                        below.host_entries = Saturating(1);
                    }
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
        expansion_counts(graph, owner, |child, _| expanded.live[child].inlined())
            .map_err(|error| AieError(error.to_string()))?;
    }
    Ok(expanded)
}

/// `graph` with every non-top upper task whose leaves are not all on its own
/// fabric inlined into its parent, so each remaining upper task below the
/// top is purely PL or purely AI Engine. An upper task's tag is only the
/// default its leaves inherit; the leaves decide where the work runs.
fn by_fabric(graph: &TaskGraph, expanded: &Expansion<'_>) -> Result<Option<TaskGraph>, AieError> {
    // Pruning the source also clears empty call groups on PL movers.
    let live = &expanded.live;
    if !expanded.rewrite && live.len() == graph.tasks.len() {
        return Ok(None);
    }
    // Only cache a mixed body if a later caller can use its expanded
    // children. Bodies with no mixed children already have their final form.
    let selected = |name: &String| {
        let (&key, body) = live.get_key_value(name.as_str())?;
        body.inlined().then_some(key)
    };
    let mut last_caller = BTreeMap::new();
    for &parent in live.keys() {
        for child in graph.tasks[parent].children().filter_map(selected) {
            if child < parent {
                last_caller.insert(child, parent);
            }
        }
    }
    let mut tasks = BTreeMap::new();
    for (&name, scope) in live {
        if scope.inlined() && (scope.body == Body::Empty || !last_caller.contains_key(name)) {
            continue;
        }
        let source = &graph.tasks[name];
        let mut pending = BTreeSet::from_iter(source.children().filter_map(selected));
        if scope.inlined() && pending.is_empty() {
            continue;
        }
        let mut owner = source.clone();
        owner.tasks.retain(|_, calls| !calls.is_empty());
        if !pending.is_empty() {
            // Expand the first eligible child, including newly lifted children.
            while let Some(child) = pending.pop_first() {
                let def = (live[child].body != Body::Empty)
                    .then(|| tasks.get(child).unwrap_or_else(|| &graph.tasks[child]));
                if let Some(def) = def {
                    pending.extend(def.children().filter_map(selected));
                }
                expand(name, &mut owner, child, def).map_err(|error| {
                    AieError(format!(
                        "{error}; an upper task whose subtree mixes PL and AI Engine tasks is inlined \
                         into its parent, so it and its children must be invoked joined or detached"
                    ))
                })?;
                if last_caller.get(child) == Some(&name) {
                    tasks.remove(child);
                }
            }
            backfill_endpoints(&mut owner);
        }
        tasks.insert(name.to_owned(), owner);
    }
    tasks.retain(|name, _| selected(name).is_none());
    Ok(Some(with_tasks(graph, tasks)))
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

    let renamed = top
        .local_fifos()
        .filter(|&(_, raw)| rtl_identifier(raw) != rtl_array_name(raw) || ports.contains_key(raw));
    top.assign_fifo_names(&mut aliases, renamed);
    top.rename_fifos(aliases);
}

/// Forward references to the original top argument or invoke-site constant
/// until a kernel consumes them. Streams already have a partition index.
#[derive(Clone, Copy)]
enum Binding<'g> {
    Stream(usize),
    Scalar(&'g ArgSource),
    Memory(&'g str),
}

/// ADF declares one kernel member and source file per kernel name, and
/// one connection per stream name. Their prefixes are distinct.
/// Only keep a separate diagnostic path when the item lacks its source spelling.
fn unique<T>(
    kind: &str,
    items: Vec<(T, Option<String>)>,
    names: impl Fn(&T) -> (&String, &String),
) -> Result<Vec<T>, AieError> {
    let mut used = HashMap::with_capacity(items.len());
    for (item, source) in &items {
        let (name, original) = names(item);
        let source = source.as_ref().unwrap_or(original);
        if let Some(previous) = used.insert(name, source) {
            return Err(AieError(format!(
                "AI Engine {kind}s `{previous}` and `{source}` both produce identifier `{name}`"
            )));
        }
    }
    Ok(items.into_iter().map(|(item, _)| item).collect())
}

struct Scope<'g> {
    task: &'g str,
    prefix: IdentifierPrefix,
    source_end: usize,
    bindings: BTreeMap<&'g str, Binding<'g>>,
}

struct Builder<'g> {
    graph: &'g TaskGraph,
    top: &'g Task,
    declarations: PortDeclarations<'g>,
    expanded: &'g BTreeMap<&'g str, Leaves>,
    top_frames: TopFrames,
    // Retain only the active paths. Nested scopes remember where each
    // prefix ends, so even a deep hierarchy needs one copy of its names.
    path: String,
    source: String,
    // Generated memory channels that would bind an existing local FIFO.
    mover_conflicts: Vec<usize>,
    kernels: Vec<(AieKernel, Option<String>)>,
    streams: Vec<(AieStream, Option<String>)>,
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
            return scope.bindings.get(name).copied().ok_or_else(|| {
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
            if let Some(&binding) = scope.bindings.get(name) {
                return Ok(binding);
            }
            let binding = Binding::Stream(self.top_stream(child, port, name)?);
            scope.bindings.insert(name, binding);
            return Ok(binding);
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
    fn top_stream(&mut self, child: &str, port: &str, name: &str) -> Result<usize, AieError> {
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
                None => AieStreamKind::net(name, fifo, words)?,
            }
        } else {
            let input = external.is_some_and(|p| p.cat.is_input_stream());
            match self.top_frames {
                TopFrames::Gmio => AieStreamKind::Gmio { input },
                TopFrames::Rings => return Ok(self.push_ring(name, words, frame, input)),
            }
        };
        Ok(self.push_stream(sanitize_identifier_name(name), name, words, frame, kind))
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
        let movers = port.aie_movers.as_ref().ok_or_else(|| {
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
        prefix.append(&mut self.path, &port.name);
        let mut channel = |mover: &str, pin: MoverPort, channel: &str, bits| {
            let pl = pin.resolve(graph, mover, bits)?;
            let name = [self.path.as_str(), "_", channel].concat();
            let words = pl.width / u32::BITS;
            let kind = AieStreamKind::plio(pl.cat.is_output_stream(), words);
            if self.top.fifos.get(&name).is_some_and(|f| f.depth.is_some())
                && self.declarations.exact(&graph.top, &name).is_none()
            {
                self.mover_conflicts.push(self.streams.len());
            }
            Ok::<_, AieError>(self.push_stream(name.clone(), name, words, None, kind))
        };
        // A `tapa::burst` request is two `int64_t` values. On the shared
        // write channel both the request and the data occupy whole beats.
        let request_bits = 2 * i64::BITS;
        let reads = match &movers.reads {
            Some(mover) => Some(AieMemoryReads {
                mover: mover.clone(),
                requests: channel(mover, REQUESTS, "read_addr", request_bits)?,
                data: channel(mover, DATA, "read_data", port.width)?,
            }),
            None => None,
        };
        let writes = match &movers.writes {
            Some(mover) => {
                // A third port must be the acknowledgement stream, even
                // when a malformed declaration gives it the wrong name.
                let respond = task(graph, mover)?.ports.len() == 3;
                Some(AieMemoryWrites {
                    mover: mover.clone(),
                    requests: channel(mover, REQUESTS, "write", port.width.min(request_bits))?,
                    responses: respond
                        .then(|| channel(mover, RESPONSES, "write_resp", u32::BITS))
                        .transpose()?,
                })
            }
            None => None,
        };
        Ok(AieMemoryPort {
            memory: memory.to_owned(),
            reads,
            writes,
        })
    }

    fn push_stream(
        &mut self,
        name: String,
        fifo: impl Into<String>,
        words: u32,
        frame: Option<u32>,
        kind: AieStreamKind,
    ) -> usize {
        let fifo = fifo.into();
        let source = (!self.source.is_empty()).then(|| [self.source.as_str(), "/", &fifo].concat());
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

    /// Add the PLIOs for a top-level frame ring and return the frame
    /// stream index. An output ring also needs a count stream.
    fn push_ring(&mut self, name: &str, words: u32, frame: Option<u32>, input: bool) -> usize {
        let mut push = |plio, words, frame, role| {
            let kind = AieStreamKind::plio(input, words);
            let index = self.push_stream(plio, name, words, frame, kind);
            self.streams[index].0.ring = Some(role);
            index
        };
        let frames = push(ring_plio(name), words, frame, RingPlio::Frames);
        if !input {
            push(ring_count_plio(name), 1, None, RingPlio::Count);
        }
        frames
    }

    /// Select top-level AI Engine definitions before visiting their
    /// instances, including declarations with no instances.
    fn visit(&mut self) -> Result<(), AieError> {
        let mut root = Scope {
            task: &self.graph.top,
            prefix: IdentifierPrefix::default(),
            source_end: 0,
            bindings: BTreeMap::new(),
        };
        for (child, instances) in &self.top.tasks {
            if task(self.graph, child)?.synth != SynthTarget::Aie {
                continue;
            }
            for (index, instance) in instances.iter().enumerate() {
                if let Some((calls, scope)) = self.invoke(&mut root, (child, index, instance))? {
                    visit_instances(calls, scope, |s, call| self.invoke(s, call))?;
                }
            }
        }
        Ok(())
    }

    fn invoke(
        &mut self,
        parent: &mut Scope<'g>,
        (child, index, instance): Invocation<'g>,
    ) -> Result<Option<(impl Iterator<Item = Invocation<'g>>, Scope<'g>)>, AieError> {
        let step = instance.step;
        if step > 0 {
            return Err(AieError(format!(
                "the AI Engine task `{child}` is invoked sequentially (step {step}); \
                 AI Engine kernels run concurrently, so invoke it joined or detached"
            )));
        }
        self.source.truncate(parent.source_end);
        let mut bindings = BTreeMap::new();
        for (port, arg) in &instance.args {
            bindings.insert(port.as_str(), self.binding(parent, child, port, arg)?);
        }
        let def = task(self.graph, child)?;
        if def.level == TaskLevel::Upper && self.expanded[child].body != Body::Active {
            return Ok(None);
        }
        let name = instance.canonical_name(child, index);
        let prefix = parent.prefix.append(&mut self.path, &name);
        if !self.source.is_empty() {
            self.source.push('/');
        }
        self.source.push_str(&name);
        let mut scope = Scope {
            task: child,
            prefix,
            source_end: self.source.len(),
            bindings,
        };
        if def.level == TaskLevel::Lower {
            let kernel = self.kernel(def, scope)?;
            let source = (self.source != kernel.name).then(|| self.source.clone());
            self.kernels.push((kernel, source));
            Ok(None)
        } else {
            self.bind_nets(def, &mut scope)?;
            Ok(Some((def.invocations(), scope)))
        }
    }

    /// A declared FIFO shadows a forwarded port. A depthless endpoint
    /// on the port itself keeps the binding from its enclosing scope.
    fn bind_nets(&mut self, def: &'g Task, scope: &mut Scope<'g>) -> Result<(), AieError> {
        let local = def.fifos.iter().filter(|(name, fifo)| {
            fifo.depth.is_some() || !scope.bindings.contains_key(name.as_str())
        });
        let nets = self.declarations.logical_fifos(scope.task, def, local);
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
                AieStreamKind::net(fifo_name, fifo.definition, words)?,
            );
            scope.bindings.insert(fifo_name, Binding::Stream(stream));
        }
        Ok(())
    }

    fn kernel(&mut self, def: &Task, scope: Scope<'_>) -> Result<AieKernel, AieError> {
        let task_name = scope.task;
        let bindings = scope.bindings;
        let name = self.path.clone();
        let mut ports = Vec::with_capacity(def.ports.len().min(bindings.len()));
        for port in &def.ports {
            let kind = if port.cat.is_stream() {
                let mut streams = Vec::new();
                for channel in port.stream_names() {
                    let Some(&Binding::Stream(index)) = bindings.get(channel.as_ref()) else {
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
                    streams.push(index);
                }
                AiePortKind::Streams {
                    input: port.cat.is_input_stream(),
                    plural: port.stream_channels().is_some(),
                    streams,
                    words: port.aie_transfer_words(task_name)?,
                    frame: port.frame,
                }
            } else if port.cat.is_scalar() {
                let Some(&Binding::Scalar(value)) = bindings.get(port.name.as_str()) else {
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
                (port.cat, bindings.get(port.name.as_str()))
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
            ordered: self.expanded[task_name].memory,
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
