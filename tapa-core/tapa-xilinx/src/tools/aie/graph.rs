//! The ADF sources of an [`AiePartition`]: `graph.cpp`, `kernels.h`, and
//! one kernel wrapper per kernel under `kernels/`.
//!
//! Every ADF port TAPA generates carries 32-bit words; `tapa/aie/tapa.h`
//! reads each element as its own type, so the graph never needs the user's
//! element types. A kernel wrapper includes the rewritten translation unit
//! that defines its task, with that task's guard defined, and calls the task
//! through `tapa::aie::invoke`, which builds each parameter from its ADF port.
//! Invoke-site constants are compiled into the wrapper.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use tapa_ir::aie::package::{AieTile, ScalarArg, GMIO_FRAMES_FILE};
use tapa_ir::aie::PLIO_WIDTHS;
use tapa_ir::port::sanitize_identifier_name;
use tapa_ir::{
    AieKernel, AieMemoryPort, AiePartition, AiePortKind, AieStream, AieStreamKind, RingPlio,
    ScalarBinding,
};

use super::pl_control::{INPUT_PLIO, OUTPUT_PLIO};
use crate::error::{Result, XilinxError};

/// The per-instance wrapper name also identifies the kernel in ADF reports.
pub(super) fn kernel_function(name: &str) -> String {
    format!("tapa_aie_{name}")
}

/// The instance name of the generated graph, which XRT addresses it by. A
/// graph with a never-returning kernel is named apart, so the runtime knows
/// to run it forever and stop it rather than wait for it.
#[must_use]
const fn graph_instance(run_forever: bool) -> &'static str {
    if run_forever {
        "tapa_aie_forever"
    } else {
        "tapa_aie"
    }
}

/// Where each kernel's task is defined in the rewritten tree.
#[derive(Debug, Clone)]
pub struct KernelSource {
    /// The translation unit to include, relative to an include root.
    pub tu: String,
    /// The task's guard macros, defined before the include.
    pub defines: Vec<String>,
}

/// The simulator entry point of a graph built for x86sim or aiesim. It
/// reads the runtime parameters from `rtp.txt` in the directory the
/// simulator runs in: one line per [`runtime_parameters`] entry, in order,
/// holding the value's bits as a decimal 64-bit integer.
#[derive(Debug, Clone, Default)]
pub struct SimMain {
    /// Cycles a run-forever graph runs before the host ends it.
    pub cycles: u64,
}

/// Inputs of [`render_graph`] beyond the partition.
#[derive(Debug, Clone, Default)]
pub struct GraphOptions {
    /// Task name → where its definition lives.
    pub sources: BTreeMap<String, KernelSource>,
    /// Top scalar argument → its index among the PL kernel's arguments,
    /// which each runtime parameter carrying it is named after.
    pub rtp_args: BTreeMap<String, u32>,
    /// The PL clock driving every PLIO, in MHz.
    pub plio_mhz: Option<f64>,
    /// Drive graph control through a PLIO and per-kernel packet controllers.
    pub pl_control: bool,
    /// The simulator `main` that writes the runtime parameters and runs the
    /// graph; without it, `main` only initializes and ends the graph.
    pub sim: Option<SimMain>,
}

/// The graph's runtime parameter for scalar `port` of `kernel`, carrying
/// the top scalar argument `arg` of the PL kernel. The leading index lets
/// the runtime find which argument value to write: `rtp_<arg>_<kernel>_<port>`.
#[must_use]
fn rtp_name(used: &mut BTreeSet<String>, arg: u32, kernel: &str, port: &str) -> String {
    // Kernel and port names can both contain underscores. Keep the argument
    // index intact when disambiguating, including an already taken suffix.
    let base = format!("rtp_{arg}_{kernel}_{}", sanitize_identifier_name(port));
    let mut name = base.clone();
    let mut ordinal = 1_usize;
    while !used.insert(name.clone()) {
        ordinal += 1;
        name = format!("{base}_{ordinal}");
    }
    name
}

fn rtp_arg(options: &GraphOptions, kernel: &str, arg: &str) -> Result<u32> {
    options.rtp_args.get(arg).copied().ok_or_else(|| {
        XilinxError::AieGraph(format!(
            "the AI Engine kernel `{kernel}` reads `{arg}`, which is not a scalar argument \
             of the PL kernel"
        ))
    })
}

/// The generated files and the host arguments their entry point reads.
#[derive(Debug)]
pub struct GraphSources {
    pub files: BTreeMap<String, String>,
    pub runtime_parameters: Vec<ScalarArg>,
}

/// Render source paths relative to the graph directory.
pub fn render_graph(partition: &AiePartition, options: &GraphOptions) -> Result<GraphSources> {
    let mut text = GraphText {
        connections: Vec::with_capacity(partition.streams.len()),
        // The PL controller restarts a run-forever graph's buffers at each start.
        pin_frames: options.pl_control && partition.run_forever,
        ..GraphText::default()
    };
    for (index, stream) in partition.streams.iter().enumerate() {
        if options.pl_control && matches!(stream.name.as_str(), INPUT_PLIO | OUTPUT_PLIO) {
            return Err(XilinxError::AieGraph(format!(
                "`{}` is reserved for PL graph control",
                stream.name
            )));
        }
        if stream.ring == Some(RingPlio::Count) {
            text.counts.entry(&stream.fifo).or_insert(index);
        }
        text.drain |= matches!(stream.kind, AieStreamKind::Gmio { input: false });
        text.connections.push(Connection {
            stream,
            producer: None,
            consumer: None,
            frame: false,
        });
    }

    let mut files = BTreeMap::new();
    let mut decls = String::from(
        "// Generated by TAPA: the AI Engine kernels of this design.\n\
         #pragma once\n\n#include <adf.h>\n#include <tapa/aie/frame.h>\n\n",
    );
    for kernel in &partition.kernels {
        let params = kernel_params(kernel, &mut text, options)?;
        let signature = format!(
            "void {}({})",
            kernel_function(&kernel.name),
            params.decls.join(", ")
        );
        let _ = writeln!(decls, "{signature};");
        let source = options.sources.get(&kernel.task).ok_or_else(|| {
            XilinxError::AieGraph(format!(
                "no translation unit defines the AI Engine task `{}`",
                kernel.task
            ))
        })?;
        files.insert(
            format!("kernels/{}.cc", kernel.name),
            wrapper(kernel, &params, source, &signature),
        );
    }
    files.insert("kernels.h".to_string(), decls);
    let (source, runtime_parameters) = graph(partition, options, text)?;
    files.insert("graph.cpp".to_string(), source);
    Ok(GraphSources {
        files,
        runtime_parameters,
    })
}

/// The ADF scalar type a runtime parameter of `ctype` travels as.
fn rtp_type(ctype: &str, width: u32) -> Result<&'static str> {
    let unsigned = ctype.contains("unsigned")
        || ctype.trim_start_matches("std::").starts_with("uint")
        || ctype == "bool"
        || ctype.contains("size_t");
    let ty = match (ctype, width) {
        ("float", 32) => "float",
        (_, 8 | 1) if unsigned => "uint8",
        (_, 8) => "int8",
        (_, 16) if unsigned => "unsigned short",
        (_, 16) => "short",
        (_, 32) if unsigned => "unsigned int",
        (_, 32) => "int",
        (_, 64) if unsigned => "uint64",
        (_, 64) if !ctype.contains("double") => "int64",
        _ => {
            return Err(XilinxError::AieGraph(format!(
                "a scalar of type `{ctype}` ({width} bits) cannot reach the AI Engine; \
                 use a 8-, 16-, 32- or 64-bit integer or a float"
            )))
        }
    };
    Ok(ty)
}

/// ADF's default kernel stack, which holds the kernel's own frame and
/// spills; the task's local variables come on top of it.
const DEFAULT_STACK_BYTES: u32 = 1024;

/// The stack a kernel whose task has `locals` bytes of local variables
/// needs, kept 16-byte aligned.
fn stack_size(locals: u32) -> u64 {
    (u64::from(DEFAULT_STACK_BYTES) + u64::from(locals)).next_multiple_of(16)
}

fn gmio_words(stream: &AieStream) -> Result<u32> {
    Ok(stream
        .frame_words()
        .map_err(|err| XilinxError::AieGraph(err.0))?
        .unwrap_or(stream.words))
}

/// Use the largest NoC burst that divides a frame evenly. The minimum
/// supported burst is 64 bytes, including for shorter frames.
fn gmio_burst(words: u32) -> u32 {
    [256, 128]
        .into_iter()
        .find(|bytes| words.is_multiple_of(bytes / 4))
        .unwrap_or(64)
}

/// The throughput every GMIO asks of the NoC, in MB/s.
const GMIO_MBPS: u32 = 1000;

/// A kernel wrapper's ADF parameters, each named by its position
/// (`tapa_arg<i>`, with the port it carries in a comment) so that no port
/// name, nor a name TAPA derives from one, can collide with another
/// parameter or with what the wrapper declares.
#[derive(Default)]
struct KernelParams<'a> {
    kernel: &'a str,
    /// ADF numbers inputs, outputs and inouts separately in declaration order.
    inputs: usize,
    outputs: usize,
    frame_counts: usize,
    decls: Vec<String>,
    /// What the task receives, in its parameter order.
    args: Vec<String>,
    /// Each output GMIO leaves a transfer posted. On the host's drain
    /// run, every kernel skips its task and releases one frame on each
    /// GMIO it writes, retiring the pending transfers.
    drain: Option<String>,
    /// Each counted output's frame, local counter, report parameter and
    /// whether the report goes through a ring's count PLIO.
    counted: Vec<(String, String, String, bool)>,
}

impl KernelParams<'_> {
    fn push(&mut self, ty: &str, what: &str) -> String {
        let name = format!("tapa_arg{}", self.decls.len());
        self.decls.push(format!("{ty} {name} /* {what} */"));
        name
    }

    /// Declare and connect one channel together so that wrapper and ADF
    /// port order cannot drift. A shared buffer stays where the compiler
    /// puts it. Pinning it to both kernels would ask for two locations.
    fn stream<'s>(
        &mut self,
        graph: &mut GraphText<'s>,
        what: &str,
        stream: usize,
        input: bool,
        words: Option<u32>,
    ) -> Result<(String, &'s AieStream)> {
        let connection = graph.connections.get_mut(stream).ok_or_else(|| {
            XilinxError::AieGraph(format!(
                "AI Engine kernel `{}` refers to unknown stream {stream}",
                self.kernel
            ))
        })?;
        let (ty, dir, index) = if input {
            ("input", "in", &mut self.inputs)
        } else {
            ("output", "out", &mut self.outputs)
        };
        let kernel = self.kernel;
        let port = format!("k_{kernel}.{dir}[{index}]");
        *index += 1;
        if graph.pin_frames
            && words.is_some()
            && !matches!(connection.stream.kind, AieStreamKind::Net { .. })
        {
            let _ = writeln!(
                graph.pins,
                "    adf::location<adf::buffer>({port}) = adf::location<adf::kernel>(k_{kernel});"
            );
        }
        connection.bind(!input, port, words.is_some())?;
        let ty = match words {
            Some(n) => format!("tapa::aie::{ty}_frame<int32, {n}>&"),
            None => format!("{ty}_stream<int32>*"),
        };
        Ok((self.push(&ty, what), connection.stream))
    }

    /// After the task returns, report the number of frames it released
    /// to the host via a ring's count PLIO or a GMIO runtime parameter.
    fn report_frames(
        &mut self,
        graph: &mut GraphText<'_>,
        stream: &AieStream,
        frame: String,
        local: String,
    ) -> Result<()> {
        let what = format!("frames of {}", stream.name);
        let plio = stream.ring == Some(RingPlio::Frames);
        let report = if plio {
            let fifo = &stream.fifo;
            let index = graph.counts.get(fifo.as_str()).ok_or_else(|| {
                XilinxError::AieGraph(format!("the ring of `{fifo}` has no count PLIO"))
            })?;
            self.stream(graph, &what, *index, false, None)?.0
        } else {
            let rtp = format!("frames_{}", stream.name);
            let _ = writeln!(graph.members, "  adf::port<adf::inout> {rtp};");
            let _ = writeln!(
                graph.body,
                "    adf::connect<adf::parameter>(adf::async(k_{}.inout[{}]), {rtp});",
                self.kernel, self.frame_counts
            );
            self.frame_counts += 1;
            self.push("int32 &", &what)
        };
        self.counted.push((frame, local, report, plio));
        Ok(())
    }

    /// A write request and its data share one port. A channel the task
    /// never uses has no ADF parameter and is null in the memory argument.
    fn memory(
        &mut self,
        graph: &mut GraphText<'_>,
        name: &str,
        memory: &AieMemoryPort,
    ) -> Result<String> {
        let mut channel = |suffix: &str, stream: Option<usize>, input| {
            stream.map_or_else(
                || Ok("nullptr".to_owned()),
                |i| {
                    self.stream(graph, &format!("{name}.{suffix}"), i, input, None)
                        .map(|(param, _)| param)
                },
            )
        };
        let reads = memory.reads.as_ref();
        let writes = memory.writes.as_ref();
        let address = channel("read_addr", reads.map(|r| r.requests), false)?;
        let data = channel("read_data", reads.map(|r| r.data), true)?;
        let write = channel("write", writes.map(|w| w.requests), false)?;
        let response = channel("write_resp", writes.and_then(|w| w.responses), true)?;
        Ok(format!(
            "tapa::aie::memory{{{address}, {data}, {write}, {write}, {response}}}"
        ))
    }
}

/// One ADF kernel parameter per stream channel, frame or runtime scalar,
/// then the drain flag, then one frame count per GMIO or ring
/// the kernel writes.
fn kernel_params<'a>(
    kernel: &'a AieKernel,
    graph: &mut GraphText<'_>,
    options: &GraphOptions,
) -> Result<KernelParams<'a>> {
    // Counts follow the output streams in parameter order. Keep each
    // counter with its frame until the trailing report ports are declared.
    let mut reports = Vec::new();
    let k = graph.kernel(kernel);
    let mut params = KernelParams {
        kernel: &kernel.name,
        ..KernelParams::default()
    };
    for port in &kernel.ports {
        let name = sanitize_identifier_name(&port.name);
        let arg = match &port.kind {
            AiePortKind::Streams {
                input,
                streams: channels,
                plural,
                ..
            } => {
                let words = port
                    .frame_words()
                    .map_err(|err| XilinxError::AieGraph(err.0))?;
                let mut argument = |what: &str, stream| {
                    let (param, channel) = params.stream(graph, what, stream, *input, words)?;
                    if *input || !channel.is_top_frame() {
                        return Ok(param);
                    }
                    if *plural {
                        return Err(XilinxError::AieGraph(format!(
                            "the port `{}` of the AI Engine kernel `{}` writes the top's stream \
                             argument `{}` from a channel of an `ostreams` port; bind it to a single \
                             frame port",
                            port.name, kernel.name, channel.fifo
                        )));
                    }
                    let local = format!("tapa_frames{}", reports.len());
                    let counted = format!("tapa::aie::count({param}, {local})");
                    reports.push((channel, param, local));
                    Ok(counted)
                };
                if *plural {
                    let args = channels
                        .iter()
                        .enumerate()
                        .map(|(i, &id)| argument(&format!("{name}[{i}]"), id))
                        .collect::<Result<Vec<_>>>()?;
                    format!("tapa::aie::pack({})", args.join(", "))
                } else if let [id] = channels.as_slice() {
                    argument(&name, *id)?
                } else {
                    return Err(XilinxError::AieGraph(format!(
                        "the port `{}` of the AI Engine kernel `{}` needs exactly one stream",
                        port.name, kernel.name
                    )));
                }
            }
            AiePortKind::Scalar {
                ctype,
                width,
                value: ScalarBinding::Runtime(arg),
            } => {
                let ty = rtp_type(ctype, *width)?;
                let index = rtp_arg(options, &kernel.name, arg)?;
                let rtp = rtp_name(&mut graph.rtp_names, index, &kernel.name, &port.name);
                graph.input_parameter(&k, &rtp, params.inputs, options.pl_control);
                params.inputs += 1;
                if options.sim.is_some() {
                    graph.rtps.push((
                        rtp,
                        ty,
                        ScalarArg {
                            index,
                            name: arg.to_owned(),
                        },
                    ));
                }
                params.push(ty, &name)
            }
            AiePortKind::Scalar {
                value: ScalarBinding::Constant(value),
                ..
            } => format!("tapa::aie::bits{{{:#x}ULL}}", value.value),
            AiePortKind::Memory(memory) => params.memory(graph, &name, memory)?,
        };
        params.args.push(arg);
    }
    if graph.drain {
        graph.input_parameter(&k, &format!("drain_{}", kernel.name), params.inputs, false);
        params.drain = Some(params.push("int32", "drain"));
    }
    for (channel, frame, local) in reports {
        params.report_frames(graph, channel, frame, local)?;
    }
    Ok(params)
}

fn wrapper(
    kernel: &AieKernel,
    params: &KernelParams<'_>,
    source: &KernelSource,
    signature: &str,
) -> String {
    let mut out = format!(
        "// Generated by TAPA: AI Engine kernel `{}` of task `{}`.\n",
        kernel.name, kernel.task
    );
    for define in &source.defines {
        let _ = writeln!(out, "#define {define}");
    }
    if kernel.ordered {
        let _ = writeln!(out, "#define TAPA_AIE_ORDERED_STREAMS");
    }
    let _ = write!(out, "#include \"{}\"\n\n{signature} {{\n", source.tu);
    if let Some(drain) = &params.drain {
        let _ = writeln!(out, "  if ({drain} != 0) {{");
        for (frame, ..) in &params.counted {
            let _ = writeln!(out, "    {frame}.acquire();\n    {frame}.release();");
        }
        out.push_str("    return;\n  }\n");
    }
    for (_, local, ..) in &params.counted {
        let _ = writeln!(out, "  int32 {local} = 0;");
    }
    let _ = write!(out, "  tapa::aie::invoke({}", kernel.call);
    for arg in &params.args {
        let _ = write!(out, ", {arg}");
    }
    out.push_str(");\n");
    for (_, local, report, plio) in &params.counted {
        let _ = if *plio {
            // With TLAST: the interface to the PL holds a lone 32-bit word
            // until a second one arrives, and none follows the count.
            writeln!(out, "  writeincr({report}, {local}, true);")
        } else {
            writeln!(out, "  {report} = {local};")
        };
    }
    out.push_str("}\n");
    out
}

/// Each stream connects one producer and one consumer. Kernels and
/// external interfaces claim their ends before any nets are emitted.
struct Connection<'a> {
    stream: &'a AieStream,
    producer: Option<String>,
    consumer: Option<String>,
    /// A frame at either end selects a buffer connection.
    frame: bool,
}

impl Connection<'_> {
    fn bind(&mut self, produces: bool, port: String, frame: bool) -> Result<()> {
        let (slot, role) = if produces {
            (&mut self.producer, "producers")
        } else {
            (&mut self.consumer, "consumers")
        };
        if let Some(first) = slot {
            return Err(XilinxError::AieGraph(format!(
                "AI Engine stream `{}` has two {role}: `{first}` and `{port}`",
                self.stream.fifo
            )));
        }
        *slot = Some(port);
        self.frame |= frame;
        Ok(())
    }
}

/// Class members, constructor body and the buffer placements that follow the connections.
#[derive(Default)]
struct GraphText<'s> {
    connections: Vec<Connection<'s>>,
    counts: BTreeMap<&'s str, usize>,
    drain: bool,
    pin_frames: bool,
    members: String,
    body: String,
    pins: String,
    rtp_names: BTreeSet<String>,
    /// The simulation entry point writes each runtime parameter in graph order.
    rtps: Vec<(String, &'static str, ScalarArg)>,
}

impl GraphText<'_> {
    fn kernel(&mut self, kernel: &AieKernel) -> String {
        let k = format!("k_{}", kernel.name);
        let _ = writeln!(self.members, "  adf::kernel {k};");
        let _ = writeln!(
            self.body,
            "    {k} = adf::kernel::create({function});\n    \
             adf::source({k}) = \"kernels/{name}.cc\";\n    \
             adf::runtime<adf::ratio>({k}) = 0.9;",
            function = kernel_function(&kernel.name),
            name = kernel.name
        );
        if let Some(AieTile { column, row }) = kernel.location {
            let _ = writeln!(
                self.body,
                "    adf::location<adf::kernel>({k}) = adf::tile({column}, {row});"
            );
        }
        if let Some(locals) = kernel.stack_bytes {
            let _ = writeln!(
                self.body,
                "    adf::stack_size({k}) = {};",
                stack_size(locals)
            );
        }
        k
    }

    fn input_parameter(&mut self, k: &str, rtp: &str, input: usize, pin: bool) {
        let _ = writeln!(self.members, "  adf::port<adf::input> {rtp};");
        let _ = writeln!(
            self.body,
            "    adf::connect<adf::parameter>({rtp}, adf::async({k}.in[{input}]));"
        );
        if pin {
            let _ = writeln!(
                self.body,
                "    adf::single_buffer({k}.in[{input}]);\n    \
                 adf::location<adf::buffer>({k}.in[{input}]) = \
                 adf::location<adf::kernel>({k});"
            );
        }
    }

    /// A PLIO streams one beat at a time. A GMIO transfers whole frames.
    fn external(&mut self, connection: &mut Connection<'_>, freq: &str) -> Result<()> {
        let stream = connection.stream;
        let name = &stream.name;
        let (input, kind, id, args, frame) = match stream.kind {
            AieStreamKind::Net { .. } => return Ok(()),
            AieStreamKind::Plio { width, .. } if !PLIO_WIDTHS.contains(&width) => {
                return Err(XilinxError::AieGraph(format!(
                    "PLIO `{name}` has unsupported width {width}, expected 32, 64 or 128"
                )));
            }
            AieStreamKind::Plio { input, width } => (
                input,
                "plio",
                format!("p_{name}"),
                format!("adf::plio_{width}_bits, \"data/{name}.txt\"{freq}"),
                false,
            ),
            AieStreamKind::Gmio { input } => (
                input,
                "gmio",
                format!("g_{name}"),
                format!("{}, {GMIO_MBPS}", gmio_burst(gmio_words(stream)?)),
                true,
            ),
        };
        let (direction, end) = if input {
            ("input", "out")
        } else {
            ("output", "in")
        };
        let class = format!("{direction}_{kind}");
        let _ = writeln!(self.members, "  adf::{class} {id};");
        let _ = writeln!(
            self.body,
            "    {id} = adf::{class}::create(\"{name}\", {args});"
        );
        connection.bind(input, format!("{id}.{end}[0]"), frame)
    }

    /// TAPA's PL controller writes each kernel's tile through the packet
    /// controller there, `control_<kernel>`: a split routes each packet id
    /// to one tile (`pl_control::control_tiles`). Each packet controller
    /// answers a read on its own packet id, merged into `tapa_ctrl_ret`.
    /// The kernel's stack, and ADF's iteration count beside it, stay on that
    /// tile. The nets to and from a controller are numbered, apart from the
    /// streams' `n_<stream>`.
    fn pl_control(&mut self, kernels: &[AieKernel], freq: &str) {
        let n = kernels.len();
        let _ = writeln!(
            self.members,
            "  adf::input_plio p_tapa_ctrl;\n  adf::output_plio p_tapa_ctrl_ret;\n  \
             adf::pktsplit<{n}> tapa_ctrl_split;\n  adf::pktmerge<{n}> tapa_ctrl_merge;"
        );
        let _ = writeln!(
            self.body,
            "    p_tapa_ctrl = adf::input_plio::create(\"{INPUT_PLIO}\", \
             adf::plio_32_bits, \"data/{INPUT_PLIO}.txt\"{freq});\n    \
             p_tapa_ctrl_ret = adf::output_plio::create(\"{OUTPUT_PLIO}\", \
             adf::plio_32_bits, \"data/{OUTPUT_PLIO}.txt\"{freq});\n    \
             tapa_ctrl_split = adf::pktsplit<{n}>::create();\n    \
             tapa_ctrl_merge = adf::pktmerge<{n}>::create();\n    \
             adf::connect<adf::pktstream> n_tapa_ctrl\
             (p_tapa_ctrl.out[0], tapa_ctrl_split.in[0]);\n    \
             adf::connect<adf::pktstream> n_tapa_ctrl_ret\
             (tapa_ctrl_merge.out[0], p_tapa_ctrl_ret.in[0]);"
        );
        for (index, kernel) in kernels.iter().enumerate() {
            let control = format!("control_{}", kernel.name);
            let k = format!("k_{}", kernel.name);
            let _ = writeln!(self.members, "  adf::pktcontrol {control};");
            let _ = writeln!(
                self.body,
                "    {control} = adf::pktcontrol::create(true);\n    \
                 adf::connect<adf::pktstream, adf::pktstream> tapa_ctrl_to_{index}\
                 (tapa_ctrl_split.out[{index}], {control}.in[0]);\n    \
                 adf::connect<adf::pktstream, adf::pktstream> tapa_ctrl_from_{index}\
                 ({control}.out[0], tapa_ctrl_merge.in[{index}]);\n    \
                 adf::location<adf::interconnect>({control}) = \
                 adf::location<adf::kernel>({k});\n    \
                 adf::location<adf::stack>({k}) = adf::location<adf::kernel>({k});"
            );
        }
    }

    fn connect(&mut self, connection: Connection<'_>) -> Result<()> {
        let stream = connection.stream;
        let (Some(src), Some(dst)) = (connection.producer, connection.consumer) else {
            return Err(XilinxError::AieGraph(format!(
                "AI Engine stream `{}` lacks a producer or a consumer",
                stream.fifo
            )));
        };
        let net = format!("n_{}", stream.name);
        let frame = connection.frame;
        let kind = if frame { "" } else { "<adf::stream>" };
        let _ = writeln!(self.body, "    adf::connect{kind} {net}({src}, {dst});");
        if let AieStreamKind::Net { depth_words } = stream.kind {
            if !frame && depth_words > 0 {
                let _ = writeln!(self.body, "    adf::fifo_depth({net}) = {depth_words};");
            }
        }
        Ok(())
    }
}

fn graph(
    partition: &AiePartition,
    options: &GraphOptions,
    mut text: GraphText<'_>,
) -> Result<(String, Vec<ScalarArg>)> {
    let mut connections = std::mem::take(&mut text.connections);
    let freq = options
        .plio_mhz
        .map(|mhz| format!(", {mhz}"))
        .unwrap_or_default();
    if options.pl_control {
        text.pl_control(&partition.kernels, &freq);
    }
    for connection in &mut connections {
        text.external(connection, &freq)?;
    }
    for connection in connections {
        text.connect(connection)?;
    }
    text.body.push_str(&text.pins);
    let graph = graph_instance(partition.run_forever);
    let mut out = format!(
        "// Generated by TAPA: the AI Engine graph of this design.\n\
         #include <adf.h>\n\n#include \"kernels.h\"\n\n\
         class TapaAieGraph : public adf::graph {{\n public:\n{members}\n  \
         TapaAieGraph() {{\n{body}  }}\n}};\n\nTapaAieGraph {graph};\n",
        members = text.members,
        body = text.body,
    );
    // `aiecompiler --target=hw` builds a simulation model of the PS side
    // too, which needs an entry point even when only `libadf.a` is wanted.
    match &options.sim {
        Some(sim) => out.push_str(&sim_main(partition, &text.rtps, sim, text.drain)?),
        None => {
            let _ = write!(
                out,
                "\n#if defined(__AIESIM__) || defined(__X86SIM__)\n\
                 // A simulation package builds the graph with its own entry point.\n\
                 int main() {{\n  {graph}.init();\n  {graph}.end();\n  \
                 return 0;\n}}\n#endif\n"
            );
        }
    }
    Ok((out, text.rtps.into_iter().map(|(_, _, arg)| arg).collect()))
}

/// What a simulator entry point needs to move GMIO frames. A stream file
/// holds 32-bit words with `TLAST` lines between frames, as frt writes and
/// reads a PLIO's. Live, x86sim lets host threads post and wait on GMIOs,
/// so each frame moves as it arrives; aiesim does not, so a replay posts
/// every input frame, and room for every output frame software simulation
/// wrote, before the graph runs.
const GMIO_SIM_HELPERS: &str = r#"
namespace {

// The next 32-bit word of a stream file, past its `TLAST` markers.
bool tapa_word(std::istream& in, int32_t& word) {
  std::string token;
  while (in >> token) {
    if (token != "TLAST") {
      word = static_cast<int32_t>(std::stoll(token));
      return true;
    }
  }
  return false;
}

// Appends one frame to a stream file.
void tapa_put(std::ostream& out, const int32_t* frame, size_t words) {
  for (size_t i = 0; i < words; ++i) out << frame[i] << '\n';
  out.flush();
}

#if defined(__X86SIM__)
// Posts each frame of `path` as it arrives, one transfer at a time.
void tapa_feed(adf::input_gmio& gmio, const char* path, size_t words) {
  std::ifstream in(path);
  auto* frame = static_cast<int32_t*>(adf::GMIO::malloc(words * 4));
  for (;;) {
    for (size_t i = 0; i < words; ++i) {
      if (!tapa_word(in, frame[i])) return;
    }
    gmio.gm2aie_nb(frame, words * 4);
    gmio.wait();
  }
}

// Appends each frame `gmio` delivers to `path`, one transfer at a time.
void tapa_drain(adf::output_gmio& gmio, const char* path, size_t words,
                std::atomic<int>& done) {
  std::ofstream out(path);
  auto* frame = static_cast<int32_t*>(adf::GMIO::malloc(words * 4));
  for (;;) {
    gmio.aie2gm_nb(frame, words * 4);
    gmio.wait();
    tapa_put(out, frame, words);
    done.fetch_add(1);
  }
}
#else
// Posts every frame of `path` in one transfer.
void tapa_feed(adf::input_gmio& gmio, const char* path) {
  std::ifstream in(path);
  std::vector<int32_t> words;
  for (int32_t word = 0; tapa_word(in, word);) words.push_back(word);
  if (words.empty()) return;
  void* buf = adf::GMIO::malloc(words.size() * 4);
  std::memcpy(buf, words.data(), words.size() * 4);
  gmio.gm2aie_nb(buf, words.size() * 4);
}
#endif

}  // namespace
"#;

fn sim_main(
    partition: &AiePartition,
    rtps: &[(String, &'static str, ScalarArg)],
    sim: &SimMain,
    drain: bool,
) -> Result<String> {
    let graph = graph_instance(partition.run_forever);
    let gmios: Vec<(&AieStream, bool)> = partition
        .streams
        .iter()
        .filter_map(|stream| match stream.kind {
            AieStreamKind::Gmio { input } => Some((stream, input)),
            _ => None,
        })
        .collect();
    let mut out = String::from(
        "\n#if defined(__AIESIM__) || defined(__X86SIM__)\n#include <cstdint>\n\
         #include <cstring>\n#include <fstream>\n",
    );
    if !gmios.is_empty() {
        out.push_str(
            "#include <atomic>\n#include <cstdio>\n#include <cstdlib>\n#include <string>\n\
             #include <thread>\n#include <vector>\n",
        );
        out.push_str(GMIO_SIM_HELPERS);
    }
    let _ = write!(
        out,
        "\nint main() {{\n  {graph}.init();\n  std::ifstream rtp(\"rtp.txt\");\n"
    );
    // A simulation runs once, so it never drains.
    if drain {
        for kernel in &partition.kernels {
            let _ = writeln!(out, "  {graph}.update({graph}.drain_{}, 0);", kernel.name);
        }
    }
    for (rtp, ty, _) in rtps {
        let _ = writeln!(
            out,
            "  {{\n    uint64_t bits = 0;\n    rtp >> bits;\n    {ty} value;\n    \
             std::memcpy(&value, &bits, sizeof value);\n    \
             {graph}.update({graph}.{rtp}, value);\n  }}"
        );
    }
    // ADF's `run(0)` runs zero iterations; `run()` runs until `end()`.
    if partition.run_forever {
        let _ = writeln!(out, "  {graph}.run();\n  {graph}.wait({});", sim.cycles);
    } else if gmios.is_empty() {
        let _ = writeln!(out, "  {graph}.run(1);");
    } else {
        out.push_str(&gmio_run(graph, &gmios)?);
    }
    let _ = writeln!(out, "  {graph}.end();\n  return 0;\n}}\n#endif");
    Ok(out)
}

/// One run of a graph with GMIOs: live on x86sim, a replay on aiesim. Each
/// waits until every output has the frames the kernels report writing.
fn gmio_run(graph: &str, gmios: &[(&AieStream, bool)]) -> Result<String> {
    let mut live = String::new();
    let mut replay = format!("  std::ifstream expected(\"{GMIO_FRAMES_FILE}\");\n");
    let mut live_wait = String::new();
    let mut replay_wait = String::new();
    for (stream, input) in gmios {
        let name = &stream.name;
        let words = gmio_words(stream)?;
        if *input {
            let _ = writeln!(
                live,
                "  std::thread(tapa_feed, std::ref({graph}.g_{name}), \"data/{name}.txt\", \
                 size_t{{{words}}}).detach();"
            );
            let _ = writeln!(
                replay,
                "  tapa_feed({graph}.g_{name}, \"data/{name}.txt\");"
            );
            continue;
        }
        let _ = writeln!(
            live,
            "  std::atomic<int> done_{name}{{0}};\n  \
             std::thread(tapa_drain, std::ref({graph}.g_{name}), \"data/{name}.txt\", \
             size_t{{{words}}}, std::ref(done_{name})).detach();"
        );
        let _ = writeln!(
            replay,
            "  long expected_{name} = 0;\n  expected >> expected_{name};\n  \
             int32_t* out_{name} = nullptr;\n  \
             if (expected_{name} != 0) {{\n    \
             out_{name} = static_cast<int32_t*>(\n        \
             adf::GMIO::malloc(expected_{name} * {bytes}));\n    \
             {graph}.g_{name}.aie2gm_nb(out_{name}, expected_{name} * {bytes});\n  }}",
            bytes = u64::from(words) * 4
        );
        let _ = writeln!(
            live_wait,
            "  {{\n    int32 frames = 0;\n    {graph}.read({graph}.frames_{name}, frames);\n    \
             while (done_{name}.load() < frames) std::this_thread::yield();\n  }}"
        );
        let _ = writeln!(
            replay_wait,
            "  {{\n    int32 frames = 0;\n    {graph}.read({graph}.frames_{name}, frames);\n    \
             if (frames != expected_{name}) {{\n      \
             std::printf(\"TAPA: the graph wrote %d frame(s) to `{name}`; software \
             simulation wrote %ld\\n\", (int)frames, expected_{name});\n      \
             std::fflush(stdout);\n      std::_Exit(1);\n    }}\n    \
             if (expected_{name} != 0) {graph}.g_{name}.wait();\n    \
             std::ofstream out(\"data/{name}.txt\");\n    \
             for (long f = 0; f < expected_{name}; ++f)\n      \
             tapa_put(out, out_{name} + f * {words}, {words});\n  }}"
        );
    }
    let run = format!("  {graph}.run(1);\n  {graph}.wait();\n");
    // Feeds and drains still wait on transfers no run will fill.
    live_wait.push_str("  std::fflush(nullptr);\n  std::_Exit(0);\n");
    Ok(format!(
        "#if defined(__X86SIM__)\n{live}{run}{live_wait}#else\n{replay}{run}{replay_wait}#endif\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tapa_ir::{AieKernelPort, WireValue};

    fn streams(input: bool, streams: Vec<usize>, frame: Option<u32>) -> AiePortKind {
        AiePortKind::Streams {
            input,
            plural: streams.len() > 1,
            streams,
            words: 4,
            frame,
        }
    }

    fn port(name: &str, kind: AiePortKind) -> AieKernelPort {
        AieKernelPort {
            name: name.into(),
            kind,
        }
    }

    /// PL → `Fan` (a frame in, two channels out) → `Join` (runtime `n`,
    /// constant `k`) → PL; `Join` is pinned.
    fn partition() -> AiePartition {
        let plio = |name: &str, input| AieStream {
            name: name.into(),
            fifo: name.into(),
            words: 4,
            frame: None,
            kind: AieStreamKind::Plio { input, width: 128 },
            ring: None,
        };
        let net = |name: &str| AieStream {
            name: name.into(),
            fifo: name.into(),
            words: 4,
            frame: None,
            kind: AieStreamKind::Net { depth_words: 32 },
            ring: None,
        };
        AiePartition {
            kernels: vec![
                AieKernel {
                    name: "Fan_0".into(),
                    task: "Fan".into(),
                    call: "Fan".into(),
                    ports: vec![
                        port("in", streams(true, vec![0], Some(64))),
                        port("out", streams(false, vec![1, 2], None)),
                    ],
                    location: None,
                    stack_bytes: None,
                    ordered: false,
                },
                AieKernel {
                    name: "Join_0".into(),
                    task: "Join".into(),
                    call: "Join<2>".into(),
                    ports: vec![
                        port("in", streams(true, vec![1, 2], None)),
                        port("c", streams(false, vec![3], None)),
                        port(
                            "n",
                            AiePortKind::Scalar {
                                ctype: "uint64_t".into(),
                                width: 64,
                                value: ScalarBinding::Runtime("n".into()),
                            },
                        ),
                        port(
                            "k",
                            AiePortKind::Scalar {
                                ctype: "int".into(),
                                width: 32,
                                value: ScalarBinding::Constant(WireValue {
                                    width: 32,
                                    value: 3,
                                }),
                            },
                        ),
                    ],
                    location: Some(AieTile { column: 10, row: 1 }),
                    stack_bytes: Some(100),
                    ordered: true,
                },
            ],
            streams: vec![
                plio("a_q", true),
                net("fan"),
                net("fan_1"),
                plio("c_q", false),
            ],
            run_forever: false,
            pl_less: false,
        }
    }

    #[test]
    fn a_memory_port_takes_one_adf_port_per_channel_its_body_uses() {
        let plio = |name: &str, input, width| AieStream {
            name: name.into(),
            fifo: name.into(),
            words: width / 32,
            frame: None,
            kind: AieStreamKind::Plio { input, width },
            ring: None,
        };
        let memory = tapa_ir::AieMemoryPort {
            memory: "buf".into(),
            reads: Some(tapa_ir::AieMemoryReads {
                mover: "Reads".into(),
                requests: 0,
                data: 1,
            }),
            writes: None,
        };
        let partition = AiePartition {
            kernels: vec![AieKernel {
                name: "Scale_0".into(),
                task: "Scale".into(),
                call: "Scale".into(),
                ports: vec![port("mem", AiePortKind::Memory(memory))],
                location: None,
                stack_bytes: None,
                ordered: true,
            }],
            streams: vec![
                plio("Scale_0_mem_read_addr", false, 128),
                plio("Scale_0_mem_read_data", true, 32),
            ],
            run_forever: false,
            pl_less: false,
        };
        let options = GraphOptions {
            sources: BTreeMap::from([(
                "Scale".into(),
                KernelSource {
                    tu: "design.cpp".into(),
                    defines: vec!["TAPA_TASK_DEF_Scale".into()],
                },
            )]),
            rtp_args: BTreeMap::new(),
            plio_mhz: None,
            pl_control: false,
            sim: None,
        };
        let files = render_graph(&partition, &options).expect("render").files;
        assert!(
            files["kernels/Scale_0.cc"].contains(
                "void tapa_aie_Scale_0(output_stream<int32>* tapa_arg0 /* mem.read_addr */, \
                 input_stream<int32>* tapa_arg1 /* mem.read_data */) {\n  \
                 tapa::aie::invoke(Scale, tapa::aie::memory{tapa_arg0, tapa_arg1, \
                 nullptr, nullptr, nullptr});\n}\n"
            ),
            "{}",
            files["kernels/Scale_0.cc"]
        );
        let graph = &files["graph.cpp"];
        assert!(
            graph.contains("(k_Scale_0.out[0], p_Scale_0_mem_read_addr.in[0])"),
            "{graph}"
        );
        assert!(
            graph.contains("(p_Scale_0_mem_read_data.out[0], k_Scale_0.in[0])"),
            "{graph}"
        );
    }

    fn graph_options(sim: Option<SimMain>, pl_control: bool) -> GraphOptions {
        let source = |task: &str| KernelSource {
            tu: "design.cpp".into(),
            defines: vec![format!("TAPA_TASK_DEF_{task}")],
        };
        GraphOptions {
            sources: BTreeMap::from([
                ("Fan".into(), source("Fan")),
                ("Join".into(), source("Join")),
            ]),
            rtp_args: BTreeMap::from([("n".into(), 3)]),
            plio_mhz: Some(312.5),
            pl_control,
            sim,
        }
    }

    fn render_with_control(
        partition: &AiePartition,
        sim: Option<SimMain>,
        pl_control: bool,
    ) -> GraphSources {
        render_graph(partition, &graph_options(sim, pl_control)).expect("render")
    }

    #[test]
    fn stream_bindings_must_name_one_existing_endpoint_per_direction() {
        let options = graph_options(None, false);
        for (input, channels, expected) in [
            (false, vec![], "exactly one stream"),
            (false, vec![99], "unknown stream 99"),
            (true, vec![99], "unknown stream 99"),
            (false, vec![1, 1], "two producers"),
            (true, vec![1, 1], "two consumers"),
        ] {
            let mut graph = partition();
            let port = if input {
                &mut graph.kernels[1].ports[0]
            } else {
                &mut graph.kernels[0].ports[1]
            };
            port.kind = streams(input, channels, None);
            let error = render_graph(&graph, &options).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        let mut graph = partition();
        graph.streams[0].kind = AieStreamKind::Plio {
            input: true,
            width: 96,
        };
        let error = render_graph(&graph, &options).expect_err("no adf::plio_96_bits");
        assert!(
            error.to_string().contains("unsupported width 96"),
            "{error}"
        );
    }

    fn render(sim: Option<SimMain>) -> GraphSources {
        render_with_control(&partition(), sim, false)
    }

    #[test]
    fn kernels_take_word_ports_and_call_the_task() {
        let files = render(None).files;
        assert_eq!(
            files["kernels/Join_0.cc"],
            "// Generated by TAPA: AI Engine kernel `Join_0` of task `Join`.\n\
             #define TAPA_TASK_DEF_Join\n\
             #define TAPA_AIE_ORDERED_STREAMS\n\
             #include \"design.cpp\"\n\n\
             void tapa_aie_Join_0(input_stream<int32>* tapa_arg0 /* in[0] */, \
             input_stream<int32>* tapa_arg1 /* in[1] */, \
             output_stream<int32>* tapa_arg2 /* c */, uint64 tapa_arg3 /* n */) {\n  \
             tapa::aie::invoke(Join<2>, tapa::aie::pack(tapa_arg0, tapa_arg1), tapa_arg2, \
             tapa_arg3, tapa::aie::bits{0x3ULL});\n}\n"
        );
        assert!(files["kernels.h"].contains(
            "void tapa_aie_Fan_0(tapa::aie::input_frame<int32, 256>& tapa_arg0 /* in */, \
             output_stream<int32>* tapa_arg1 /* out[0] */, \
             output_stream<int32>* tapa_arg2 /* out[1] */);"
        ));
    }

    #[test]
    fn parameterless_task_is_the_only_argument_to_invoke() {
        let mut graph = partition();
        graph.kernels.truncate(1);
        graph.kernels[0].ports.clear();
        graph.streams.clear();
        let files = render_with_control(&graph, None, false).files;
        assert!(files["kernels/Fan_0.cc"]
            .contains("void tapa_aie_Fan_0() {\n  tapa::aie::invoke(Fan);\n}"));
    }

    #[test]
    fn graph_numbers_ports_per_direction_and_wires_every_stream() {
        let graph = &render(None).files["graph.cpp"];
        for line in [
            "p_a_q = adf::input_plio::create(\"a_q\", adf::plio_128_bits, \"data/a_q.txt\", \
             312.5);",
            "adf::connect n_a_q(p_a_q.out[0], k_Fan_0.in[0]);",
            "adf::connect<adf::stream> n_fan_1(k_Fan_0.out[1], k_Join_0.in[1]);",
            "adf::fifo_depth(n_fan_1) = 32;",
            "adf::connect<adf::parameter>(rtp_3_Join_0_n, adf::async(k_Join_0.in[2]));",
            "adf::connect<adf::stream> n_c_q(k_Join_0.out[0], p_c_q.in[0]);",
            "adf::location<adf::kernel>(k_Join_0) = adf::tile(10, 1);",
            "adf::stack_size(k_Join_0) = 1136;",
            "TapaAieGraph tapa_aie;",
        ] {
            assert!(graph.contains(line), "missing `{line}` in:\n{graph}");
        }
        assert!(
            graph.contains("int main() {\n  tapa_aie.init();\n  tapa_aie.end();"),
            "a bare entry point for the hardware build's PS model"
        );
        assert!(
            !graph.contains("fifo_depth(n_a_q)"),
            "a PLIO takes no depth"
        );
    }

    #[test]
    fn pl_control_reaches_each_kernel_tile_through_its_own_packet_id() {
        let graph = &render_with_control(&partition(), None, true).files["graph.cpp"];
        for line in [
            "p_tapa_ctrl = adf::input_plio::create(\"tapa_ctrl\", adf::plio_32_bits, \
             \"data/tapa_ctrl.txt\", 312.5);",
            "p_tapa_ctrl_ret = adf::output_plio::create(\"tapa_ctrl_ret\", adf::plio_32_bits, \
             \"data/tapa_ctrl_ret.txt\", 312.5);",
            "adf::pktsplit<2> tapa_ctrl_split;",
            "adf::pktmerge<2> tapa_ctrl_merge;",
            "n_tapa_ctrl(p_tapa_ctrl.out[0], tapa_ctrl_split.in[0]);",
            "n_tapa_ctrl_ret(tapa_ctrl_merge.out[0], p_tapa_ctrl_ret.in[0]);",
            "control_Fan_0 = adf::pktcontrol::create(true);",
            "control_Join_0 = adf::pktcontrol::create(true);",
            "tapa_ctrl_to_0(tapa_ctrl_split.out[0], control_Fan_0.in[0]);",
            "tapa_ctrl_to_1(tapa_ctrl_split.out[1], control_Join_0.in[0]);",
            "tapa_ctrl_from_1(control_Join_0.out[0], tapa_ctrl_merge.in[1]);",
            "adf::location<adf::interconnect>(control_Join_0) = \
             adf::location<adf::kernel>(k_Join_0);",
            "adf::location<adf::stack>(k_Join_0) = adf::location<adf::kernel>(k_Join_0);",
            "adf::single_buffer(k_Join_0.in[2]);",
            "adf::location<adf::buffer>(k_Join_0.in[2]) = \
             adf::location<adf::kernel>(k_Join_0);",
        ] {
            assert!(graph.contains(line), "missing `{line}` in:\n{graph}");
        }
        assert!(
            !graph.contains("adf::location<adf::buffer>(k_Fan_0"),
            "{graph}"
        );
        assert!(!render(None).files["graph.cpp"].contains("tapa_ctrl"));

        for name in ["tapa_ctrl", "tapa_ctrl_ret"] {
            let mut reserved = partition();
            reserved.streams[0].name = name.into();
            let error = render_graph(
                &reserved,
                &GraphOptions {
                    pl_control: true,
                    ..GraphOptions::default()
                },
            )
            .expect_err("reserved PLIO name");
            assert!(error.to_string().contains("reserved for PL graph control"));
        }
    }

    /// The PL controller resets a run-forever graph's frame buffers, so each
    /// frame port to a PLIO keeps its buffers in the kernel's tile; a buffer
    /// two kernels share stays where the compiler puts it.
    #[test]
    fn a_run_forever_graph_under_pl_control_pins_its_plio_frame_buffers() {
        let mut forever = partition();
        forever.run_forever = true;
        forever.kernels[0].ports[1].kind = streams(false, vec![1, 2], Some(8));
        let graph = &render_with_control(&forever, None, true).files["graph.cpp"];
        let pins: Vec<&str> = graph
            .lines()
            .filter(|line| line.contains("adf::location<adf::buffer>"))
            .map(str::trim)
            .collect();
        assert_eq!(
            pins,
            [
                "adf::location<adf::buffer>(k_Join_0.in[2]) = adf::location<adf::kernel>(k_Join_0);",
                "adf::location<adf::buffer>(k_Fan_0.in[0]) = adf::location<adf::kernel>(k_Fan_0);",
            ],
            "{graph}"
        );
    }

    #[test]
    fn simulator_main_reads_every_runtime_parameter_at_run_time() {
        let sources = render(Some(SimMain { cycles: 0 }));
        let graph = &sources.files["graph.cpp"];
        assert!(graph.contains(
            "  std::ifstream rtp(\"rtp.txt\");\n  {\n    uint64_t bits = 0;\n    \
             rtp >> bits;\n    uint64 value;\n    std::memcpy(&value, &bits, sizeof value);\n    \
             tapa_aie.update(tapa_aie.rtp_3_Join_0_n, value);\n  }\n  \
             tapa_aie.run(1);\n  tapa_aie.end();"
        ));
        assert!(
            matches!(&sources.runtime_parameters[..], [arg] if arg.index == 3 && arg.name == "n")
        );
        let err = render_graph(
            &partition(),
            &GraphOptions {
                sim: Some(SimMain::default()),
                ..GraphOptions::default()
            },
        )
        .expect_err("no source and no argument");
        assert!(err.to_string().contains("no translation unit"), "{err}");
    }

    #[test]
    fn a_gmio_feeds_a_frame_buffer_and_its_writer_reports_and_drains_the_frames() {
        let gmio = |name: &str, input| AieStream {
            name: name.into(),
            fifo: name.into(),
            words: 4,
            frame: Some(16),
            kind: AieStreamKind::Gmio { input },
            ring: None,
        };
        let partition = AiePartition {
            kernels: vec![AieKernel {
                name: "Pass_0".into(),
                task: "Pass".into(),
                call: "Pass".into(),
                ports: vec![
                    port("in", streams(true, vec![0], Some(16))),
                    port("out", streams(false, vec![1], Some(16))),
                ],
                location: None,
                stack_bytes: None,
                ordered: false,
            }],
            streams: vec![gmio("src", true), gmio("dst", false)],
            run_forever: false,
            pl_less: true,
        };
        let options = GraphOptions {
            sources: BTreeMap::from([(
                "Pass".into(),
                KernelSource {
                    tu: "design.cpp".into(),
                    defines: Vec::new(),
                },
            )]),
            sim: Some(SimMain::default()),
            ..GraphOptions::default()
        };
        let files = render_graph(&partition, &options).expect("render").files;
        let graph = &files["graph.cpp"];
        for line in [
            "g_src = adf::input_gmio::create(\"src\", 256, 1000);",
            "adf::connect n_src(g_src.out[0], k_Pass_0.in[0]);",
            "adf::connect<adf::parameter>(adf::async(k_Pass_0.inout[0]), frames_dst);",
            "adf::connect<adf::parameter>(drain_Pass_0, adf::async(k_Pass_0.in[1]));",
            "tapa_aie.update(tapa_aie.drain_Pass_0, 0);",
            "std::thread(tapa_drain, std::ref(tapa_aie.g_dst), \"data/dst.txt\", size_t{64}",
            "tapa_aie.read(tapa_aie.frames_dst, frames);",
        ] {
            assert!(graph.contains(line), "{line}\n{graph}");
        }
        let kernel = &files["kernels/Pass_0.cc"];
        assert!(
            kernel.contains(
                "tapa::aie::output_frame<int32, 64>& tapa_arg1 /* out */, \
                 int32 tapa_arg2 /* drain */, int32 & tapa_arg3 /* frames of dst */) {\n  \
                 if (tapa_arg2 != 0) {\n    tapa_arg1.acquire();\n    tapa_arg1.release();\n    \
                 return;\n  }\n  \
                 int32 tapa_frames0 = 0;\n  \
                 tapa::aie::invoke(Pass, tapa_arg0, tapa::aie::count(tapa_arg1, tapa_frames0));\n  \
                 tapa_arg3 = tapa_frames0;\n}"
            ),
            "{kernel}"
        );

        let mut partition = partition;
        // A 256-byte burst can corrupt a short frame on a shared GMIO shim.
        for (elements, bytes) in [(4, 64), (8, 128), (12, 64)] {
            partition.kernels[0].ports[1].kind = streams(false, vec![1], Some(elements));
            partition.streams[1].frame = Some(elements);
            let files = render_graph(&partition, &options)
                .expect("short frame")
                .files;
            let output = format!("g_dst = adf::output_gmio::create(\"dst\", {bytes}, 1000);");
            assert!(files["graph.cpp"].contains(&output), "{output}");
        }
        // A frame fitting in u32 words can still exceed u32 bytes. The
        // stack allowance and alignment may cross that boundary too.
        let elements = 1 << 28;
        partition.kernels[0].stack_bytes = Some(u32::MAX);
        partition.kernels[0].ports[1].kind = streams(false, vec![1], Some(elements));
        partition.streams[1].frame = Some(elements);
        let files = render_graph(&partition, &options)
            .expect("large frame")
            .files;
        let graph = &files["graph.cpp"];
        assert!(graph.contains("expected_dst * 4294967296"));
        assert!(graph.contains("adf::stack_size(k_Pass_0) = 4294968320;"));

        partition.kernels[0].ports[1].kind = streams(false, vec![1], Some(1 << 30));
        let error = render_graph(&partition, &options).expect_err("frame exceeds u32 words");
        assert!(
            error
                .to_string()
                .contains("exceeding the representable size"),
            "{error}"
        );
    }

    #[test]
    fn runtime_parameters_distinguish_kernel_and_port_name_boundaries() {
        let mut part = partition();
        part.kernels[0].name = "A".into();
        part.kernels[1].name = "A_B".into();
        let scalar = part.kernels[1].ports[2].kind.clone();
        for name in ["B_n", "B_n_2"] {
            part.kernels[0].ports.push(port(name, scalar.clone()));
        }
        let sources = render_with_control(&part, Some(SimMain::default()), false);
        let graph = &sources.files["graph.cpp"];
        for (suffix, input) in [("", "A.in[1]"), ("_2", "A.in[2]"), ("_3", "A_B.in[2]")] {
            let name = format!("rtp_3_A_B_n{suffix}");
            assert!(
                graph.contains(&format!("({name}, adf::async(k_{input}));")),
                "{graph}"
            );
            assert!(
                graph.contains(&format!("tapa_aie.update(tapa_aie.{name}, value)")),
                "{graph}"
            );
        }
    }

    /// A kernel wrapper names its parameters and locals by position, so
    /// ports named like what it once derived from other ports (`a_0` beside
    /// the plural `a`, `frames_out` beside the counted `out`, `tapa_drain`)
    /// collide with nothing: no port name is an identifier in the wrapper.
    #[test]
    fn no_port_name_collides_with_a_wrapper_identifier() {
        let stream = |name: &str, kind| AieStream {
            name: name.into(),
            fifo: name.into(),
            words: 4,
            frame: matches!(kind, AieStreamKind::Gmio { .. }).then_some(16),
            kind,
            ring: None,
        };
        let plio = AieStreamKind::Plio {
            input: true,
            width: 128,
        };
        let runtime = |arg: &str| AiePortKind::Scalar {
            ctype: "int".into(),
            width: 32,
            value: ScalarBinding::Runtime(arg.into()),
        };
        let names = ["in", "out", "a", "a_0", "tapa_drain", "frames_out"];
        let partition = AiePartition {
            kernels: vec![AieKernel {
                name: "Pass_0".into(),
                task: "Pass".into(),
                call: "Pass".into(),
                ports: vec![
                    port(names[0], streams(true, vec![0], Some(16))),
                    port(names[1], streams(false, vec![1], Some(16))),
                    port(names[2], streams(true, vec![2, 3], None)),
                    port(names[3], streams(true, vec![4], None)),
                    port(names[4], runtime("k")),
                    port(names[5], runtime("m")),
                ],
                location: None,
                stack_bytes: None,
                ordered: false,
            }],
            streams: vec![
                stream("src", AieStreamKind::Gmio { input: true }),
                stream("dst", AieStreamKind::Gmio { input: false }),
                stream("a0", plio),
                stream("a1", plio),
                stream("x", plio),
            ],
            run_forever: false,
            pl_less: true,
        };
        let options = GraphOptions {
            sources: BTreeMap::from([(
                "Pass".into(),
                KernelSource {
                    tu: "design.cpp".into(),
                    defines: Vec::new(),
                },
            )]),
            rtp_args: BTreeMap::from([("k".into(), 0), ("m".into(), 1)]),
            ..GraphOptions::default()
        };
        let files = render_graph(&partition, &options).expect("render").files;
        let kernel = &files["kernels/Pass_0.cc"];
        let mut code = String::new();
        for chunk in kernel.split("/*") {
            code.push_str(chunk.split_once("*/").map_or(chunk, |(_, rest)| rest));
        }
        let words: Vec<&str> = code
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .collect();
        for name in names {
            assert!(
                !words.contains(&name),
                "`{name}` is an identifier in:\n{kernel}"
            );
        }
        let params: Vec<&str> = words
            .iter()
            .copied()
            .filter(|word| word.starts_with("tapa_arg"))
            .collect();
        let declared: std::collections::BTreeSet<&str> = params.iter().copied().collect();
        assert_eq!(declared.len(), 9, "{kernel}");
    }

    /// Where only PL drives the graph, a PL-less top's arguments are PLIOs
    /// to the rings of a PL kernel, and the writer sends its frame count on
    /// the output's count PLIO once its task returns: no drain run.
    #[test]
    fn a_ring_feeds_a_frame_buffer_and_its_writer_sends_the_count() {
        let ring = |name: &str, fifo: &str, input, frame, role| AieStream {
            name: name.into(),
            fifo: fifo.into(),
            words: 1,
            frame,
            kind: AieStreamKind::Plio { input, width: 32 },
            ring: Some(role),
        };
        let partition = AiePartition {
            kernels: vec![AieKernel {
                name: "Pass_0".into(),
                task: "Pass".into(),
                call: "Pass".into(),
                ports: vec![
                    port("in", streams(true, vec![0], Some(16))),
                    port("out", streams(false, vec![1], Some(16))),
                ],
                location: None,
                stack_bytes: None,
                ordered: false,
            }],
            streams: vec![
                ring("src_plio", "src", true, Some(16), RingPlio::Frames),
                ring("dst_plio", "dst", false, Some(16), RingPlio::Frames),
                ring("dst_count", "dst", false, None, RingPlio::Count),
            ],
            run_forever: false,
            pl_less: true,
        };
        let options = GraphOptions {
            sources: BTreeMap::from([(
                "Pass".into(),
                KernelSource {
                    tu: "design.cpp".into(),
                    defines: Vec::new(),
                },
            )]),
            pl_control: true,
            ..GraphOptions::default()
        };
        let files = render_graph(&partition, &options).expect("render").files;
        let graph = &files["graph.cpp"];
        for line in [
            "p_dst_count = adf::output_plio::create(\"dst_count\", adf::plio_32_bits,",
            "adf::connect n_src_plio(p_src_plio.out[0], k_Pass_0.in[0]);",
            "adf::connect n_dst_plio(k_Pass_0.out[0], p_dst_plio.in[0]);",
            "adf::connect<adf::stream> n_dst_count(k_Pass_0.out[1], p_dst_count.in[0]);",
        ] {
            assert!(graph.contains(line), "{line}\n{graph}");
        }
        assert!(!graph.contains("drain_"), "{graph}");
        assert!(!graph.contains("inout"), "{graph}");
        let kernel = &files["kernels/Pass_0.cc"];
        assert!(
            kernel.contains(
                "tapa::aie::output_frame<int32, 64>& tapa_arg1 /* out */, \
                 output_stream<int32>* tapa_arg2 /* frames of dst_plio */) {\n  \
                 int32 tapa_frames0 = 0;\n  \
                 tapa::aie::invoke(Pass, tapa_arg0, tapa::aie::count(tapa_arg1, tapa_frames0));\n  \
                 writeincr(tapa_arg2, tapa_frames0, true);\n}"
            ),
            "{kernel}"
        );
    }
}
