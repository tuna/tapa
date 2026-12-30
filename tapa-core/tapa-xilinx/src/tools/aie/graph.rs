//! The ADF sources of an [`AiePartition`]: `graph.cpp` and one wrapper
//! per kernel under `kernels/`.
//!
//! Every ADF port TAPA generates carries 32-bit words; `tapa/aie/tapa.h`
//! reads each element as its own type, so the graph never needs the user's
//! element types. A kernel wrapper includes the rewritten translation unit
//! that defines its task, with that task's guard defined, and calls the task
//! through `tapa::aie::invoke`, which builds each parameter from its ADF port.
//! Invoke-site constants are compiled into the wrapper.

use std::collections::BTreeMap;
use std::fmt::{Display, Write as _};

use askama::Template;
pub(super) use tapa_ir::aie::package::graph_instance;
use tapa_ir::aie::package::{ScalarArg, GMIO_FRAMES_FILE};
use tapa_ir::aie::{AieChannels, PLIO_WIDTHS};
use tapa_ir::port::{private_prefix_with, rtl_identifier};
use tapa_ir::{
    AieKernel, AiePartition, AiePortKind, AieStream, AieStreamKind, ArgSource, RingPlio,
};
use tapa_protocol::PortDir::{self, Input, Output};

use super::pl_control::{INPUT_PLIO, OUTPUT_PLIO};
use crate::error::{Result, XilinxError};

// Names looked up from the wrapper include the first component of a
// qualified name and the types and values in its template arguments.
fn lookup_names(call: &str) -> impl Iterator<Item = &str> {
    call.split(|c: char| !c.is_alphanumeric() && !matches!(c, ':' | '_' | '$'))
        .filter_map(|path| path.trim_start_matches("::").split("::").next())
}

pub(super) fn kernel_function(run_forever: bool, kernel: &AieKernel) -> String {
    let graph = graph_instance(run_forever);
    let call = kernel.call.trim_start_matches("::");
    // A wrapper can overload an explicitly specialized function name.
    // A namespace or a template argument must stay visible.
    let (task, args) = call.split_once('<').unwrap_or((call, ""));
    let root = task.split_once("::").map_or(call, |(root, _)| root);
    let reserved = || [graph, root].into_iter().chain(lookup_names(args));
    ["tapa_aie_", "tapa_kernel_", "tapa_entry_"]
        .into_iter()
        .map(|prefix| [prefix, &kernel.name].concat())
        .find(|symbol| reserved().all(|name| name != symbol))
        .unwrap_or_else(|| {
            let prefix = private_prefix_with("tapa_entry", 'x', reserved());
            format!("{prefix}_{}", kernel.name)
        })
}

/// Where each kernel's task is defined in the rewritten tree.
#[derive(Debug, Clone)]
pub struct KernelSource {
    /// The translation unit to include, relative to an include root.
    pub tu: String,
    /// The task's guard macros, defined before the include.
    pub defines: Vec<String>,
}

/// Inputs of [`render_graph`] beyond the partition.
#[derive(Debug, Clone, Default)]
pub struct GraphOptions<'a> {
    /// Task name → where its definition lives.
    pub sources: BTreeMap<String, KernelSource>,
    /// Top scalar argument → its index among the PL kernel's arguments,
    /// which each runtime parameter carrying it is named after.
    pub rtp_args: BTreeMap<&'a str, u32>,
    /// The PL clock driving every PLIO, in MHz.
    pub plio_mhz: Option<f64>,
    /// Drive graph control through a PLIO and per-kernel packet controllers.
    pub pl_control: bool,
    /// Generate the simulator `main` for x86sim or aiesim. A run-forever graph
    /// runs this many cycles. With `None`, `main` only initializes and ends the graph.
    pub sim_cycles: Option<u64>,
}

/// The generated files and the host arguments their entry point reads.
#[derive(Debug)]
pub struct GraphSources {
    pub files: BTreeMap<String, String>,
    /// The simulator reads `rtp.txt` in this order, one decimal 64-bit
    /// bit pattern per line.
    pub runtime_parameters: Vec<ScalarArg>,
}

/// Render source paths relative to the graph directory.
pub fn render_graph(partition: &AiePartition, options: &GraphOptions) -> Result<GraphSources> {
    let mut graph = AdfGraph {
        connections: Vec::with_capacity(partition.streams.len()),
        options,
        run_forever: partition.run_forever,
        freq: options
            .plio_mhz
            .map(|mhz| format!(", {mhz}"))
            .unwrap_or_default(),
        drain: false,
        kernels: Vec::with_capacity(partition.kernels.len()),
        runtime_parameters: Vec::new(),
    };
    for stream in &partition.streams {
        if options.pl_control && matches!(stream.name.as_str(), INPUT_PLIO | OUTPUT_PLIO) {
            return Err(XilinxError::AieGraph(format!(
                "`{}` is reserved for PL graph control",
                stream.name
            )));
        }
        graph.drain |= matches!(stream.kind, AieStreamKind::Gmio { input: false });
        graph.connections.push(Connection {
            stream,
            producer: None,
            consumer: None,
            frame: false,
            gmio_words: None,
        });
    }

    let mut cpp = String::with_capacity(AdfGraph::SIZE_HINT);
    let error = |e: askama::Error| XilinxError::Template(e.to_string());
    graph.as_header().render_into(&mut cpp).map_err(error)?;
    let mut files = BTreeMap::new();
    // Reuse the invocation buffer across kernels.
    let mut invoke = String::new();
    for kernel in &partition.kernels {
        let call = kernel.call.trim_start_matches("::");
        let function = kernel_function(graph.run_forever, kernel);
        let start = cpp.len();
        let _ = write!(cpp, "void {function}(");
        let wrapper = Wrapper {
            kernel,
            graph: &mut graph,
            args: &private_prefix_with("tapa_arg", 'x', lookup_names(call)),
            declarations: &mut cpp,
            start,
            inputs: 0,
            outputs: 0,
            ports: KernelPorts {
                function,
                ..Default::default()
            },
        }
        .render(call, &mut invoke)?;
        files.insert(format!("kernels/{}.cc", kernel.name), wrapper);
    }
    drop(invoke);
    graph.bind_external()?;

    graph.as_body().render_into(&mut cpp).map_err(error)?;
    files.insert("graph.cpp".to_string(), cpp);
    Ok(GraphSources {
        files,
        runtime_parameters: graph.runtime_parameters,
    })
}

/// The ADF scalar type a runtime parameter of `ctype` travels as.
fn rtp_type(ctype: &str, width: u32) -> Result<&'static str> {
    // tapacc resolves arithmetic aliases. A TAPA integer can keep its
    // own name, including an identifier such as `double_count`.
    let (signed, unsigned) = match (ctype, width) {
        ("float", 32) => return Ok("float"),
        (_, 8 | 1) => ("int8", "uint8"),
        (_, 16) => ("short", "unsigned short"),
        (_, 32) => ("int", "unsigned int"),
        (_, 64) if !ctype.split_ascii_whitespace().any(|word| word == "double") => {
            ("int64", "uint64")
        }
        _ => {
            return Err(XilinxError::AieGraph(format!(
                "a scalar of type `{ctype}` ({width} bits) cannot reach the AI Engine; \
                 use a 8-, 16-, 32- or 64-bit integer or a float"
            )))
        }
    };
    let is_unsigned = ctype.contains("unsigned")
        || ctype.trim_start_matches("std::").starts_with("uint")
        || ctype == "bool"
        || ctype.contains("size_t");
    Ok(if is_unsigned { unsigned } else { signed })
}

/// ADF's default kernel stack, which holds the kernel's own frame and
/// spills; the task's local variables come on top of it.
const DEFAULT_STACK_BYTES: u32 = 1024;

/// The stack a kernel whose task has `locals` bytes of local variables
/// needs, kept 16-byte aligned.
fn stack_size(locals: u32) -> u64 {
    (u64::from(DEFAULT_STACK_BYTES) + u64::from(locals)).next_multiple_of(16)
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

#[derive(Default)]
struct KernelPorts<'a> {
    function: String,
    /// Graph inputs in declaration order, with ADF port index and PL placement.
    /// Only the unpinned int32 drain flag has no runtime scalar type.
    parameters: Vec<(Box<str>, usize, Option<&'static str>)>,
    /// Each output frame count gets the next ADF inout port.
    counts: Vec<&'a str>,
    /// Only external frame buffers can be pinned to their kernel.
    pins: Vec<Pin<'a>>,
}

/// Number arguments by declaration order to avoid name collisions, and
/// ADF ports by direction. Write the signature directly into graph.cpp.
struct Wrapper<'a, 'g> {
    kernel: &'a AieKernel,
    graph: &'g mut AdfGraph<'a>,
    args: &'g str,
    declarations: &'g mut String,
    start: usize,
    inputs: usize,
    outputs: usize,
    ports: KernelPorts<'a>,
}

impl<'a> Wrapper<'a, '_> {
    fn rtp(&mut self, rtp: String, ty: Option<&'static str>, what: &str) -> &str {
        self.ports.parameters.push((rtp.into(), self.inputs, ty));
        self.inputs += 1;
        self.push(ty.unwrap_or("int32"), what)
    }

    /// Borrow the parameter name from its declaration for the call site.
    fn push(&mut self, ty: impl Display, what: impl Display) -> &str {
        // The new port has just claimed its ADF input, output or inout.
        let index = self.inputs + self.outputs + self.ports.counts.len() - 1;
        let sep = if index == 0 { "" } else { ", " };
        let signature = &mut *self.declarations;
        let _ = write!(signature, "{sep}{ty} ");
        let start = signature.len();
        let _ = write!(signature, "{}{index}", self.args);
        let end = signature.len();
        let _ = write!(signature, " /* {what} */");
        &signature[start..end]
    }

    /// Declare and connect one channel together so that wrapper and ADF
    /// port order cannot drift. A shared buffer stays where the compiler
    /// puts it. Pinning it to both kernels would ask for two locations.
    fn stream(
        &mut self,
        what: impl Display,
        (stream, input): (usize, bool),
        words: Option<u32>,
    ) -> Result<(&str, &'a AieStream)> {
        let kernel = self.kernel;
        let graph = &mut *self.graph;
        let connection = graph.connections.get_mut(stream).ok_or_else(|| {
            XilinxError::AieGraph(format!(
                "AI Engine kernel `{}` refers to unknown stream {stream}",
                kernel.name
            ))
        })?;
        let (ty, dir, index) = if input {
            ("input", Input, &mut self.inputs)
        } else {
            ("output", Output, &mut self.outputs)
        };
        let port = Pin(dir, 'k', &kernel.name, *index);
        *index += 1;
        // PL control restarts a run-forever graph's buffers at each start.
        if graph.options.pl_control
            && graph.run_forever
            && words.is_some()
            && !matches!(connection.stream.kind, AieStreamKind::Net { .. })
        {
            self.ports.pins.push(port);
        }
        connection.bind(port, words.is_some())?;
        let channel = connection.stream;
        let param = match words {
            Some(n) => self.push(format_args!("tapa::aie::{ty}_frame<int32, {n}>&"), what),
            None => self.push(format_args!("{ty}_stream<int32>*"), what),
        };
        Ok((param, channel))
    }

    /// Finish the wrapper in ADF parameter order. Declare each frame
    /// report together with the code that writes it after the task runs.
    fn finish(
        mut self,
        frames: &str,
        invoke: &mut String,
        reports: &[(&'a AieStream, Option<usize>)],
        release: &str,
    ) -> Result<String> {
        let kernel = self.kernel;
        let mut prelude = String::new();
        // Every output GMIO leaves a transfer posted. On the host's drain
        // run, skip the task and release one frame to retire each transfer.
        if self.graph.drain {
            let drain = self.rtp(format!("drain_{}", kernel.name), None, "drain");
            let _ = writeln!(
                prelude,
                "  if ({drain} != 0) {{\n{release}    return;\n  }}"
            );
        }
        for (i, (stream, count)) in reports.iter().enumerate() {
            let local = format_args!("{frames}{i}");
            let _ = writeln!(prelude, "  int32 {local} = 0;");
            let what = format_args!("frames of {}", stream.name);
            if stream.ring == Some(RingPlio::Frames) {
                let fifo = &stream.fifo;
                let index = count.ok_or_else(|| {
                    XilinxError::AieGraph(format!("the ring of `{fifo}` has no count PLIO"))
                })?;
                let (report, pin) = self.stream(what, (index, false), None)?;
                if pin.ring != Some(RingPlio::Count) || &pin.fifo != fifo {
                    return Err(XilinxError::AieGraph(format!(
                        "wrong count PLIO for the ring of `{fifo}`"
                    )));
                }
                // TLAST releases the lone word without waiting for a second.
                let _ = writeln!(invoke, "  writeincr({report}, {local}, true);");
            } else {
                self.ports.counts.push(&stream.name);
                let report = self.push("int32 &", what);
                let _ = writeln!(invoke, "  {report} = {local};");
            }
        }
        self.declarations.push(')');
        let Some(source) = self.graph.options.sources.get(&kernel.task) else {
            return Err(XilinxError::AieGraph(format!(
                "no translation unit defines the AI Engine task `{}`",
                kernel.task
            )));
        };
        let mut header = format!(
            "// Generated by TAPA: AI Engine kernel `{}` of task `{}`.\n",
            kernel.name, kernel.task
        );
        for define in &source.defines {
            let _ = writeln!(header, "#define {define}");
        }
        if kernel.ordered {
            header.push_str("#define TAPA_AIE_ORDERED_STREAMS\n");
        }
        let _ = writeln!(header, "#include \"{}\"\n", source.tu);
        let signature = &self.declarations[self.start..];
        let wrapper = [header.as_str(), signature, " {\n", &prelude, invoke, "}\n"].concat();
        self.declarations.push_str(";\n");
        self.graph.kernels.push((kernel, self.ports));
        Ok(wrapper)
    }

    /// Channels, frames and runtime scalars precede the drain flag and frame counts.
    fn render(mut self, call: &str, invoke: &mut String) -> Result<String> {
        let kernel = self.kernel;
        // Emit drain code while each output frame name still borrows the signature.
        let mut reports = Vec::new();
        let mut release = String::new();
        invoke.clear();
        let _ = write!(invoke, "  tapa::aie::invoke(::{call}");
        // Keep names in the C++ task expression visible at the call site.
        let frames = &private_prefix_with("tapa_frames", 'x', lookup_names(call));
        for port in &kernel.ports {
            let name = rtl_identifier(&port.name);
            invoke.push_str(", ");
            match &port.kind {
                AiePortKind::Streams {
                    input, channels, ..
                } => {
                    let words = port
                        .frame_words()
                        .map_err(|err| XilinxError::AieGraph(err.0))?;
                    match channels {
                        AieChannels::Single { stream, count } => {
                            let drain = self.graph.drain;
                            let (param, channel) = self.stream(name, (*stream, *input), words)?;
                            if *input || !channel.is_top_frame() {
                                invoke.push_str(param);
                                continue;
                            }
                            if drain {
                                let _ = writeln!(
                                    release,
                                    "    {param}.acquire();\n    {param}.release();"
                                );
                            }
                            let i = reports.len();
                            let _ = write!(
                                invoke,
                                "std::tuple<decltype({param}), int32*>{{{param}, &{frames}{i}}}"
                            );
                            reports.push((channel, *count));
                        }
                        AieChannels::Array(ids) => {
                            invoke.push_str("std::make_tuple(");
                            for (i, &id) in ids.iter().enumerate() {
                                if i != 0 {
                                    invoke.push_str(", ");
                                }
                                let (param, channel) =
                                    self.stream(format_args!("{name}[{i}]"), (id, *input), words)?;
                                if !input && channel.is_top_frame() {
                                    return Err(XilinxError::AieGraph(format!(
                                        "the port `{}` of the AI Engine kernel `{}` writes the top's \
                                         stream argument `{}` from a channel of an `ostreams` port; \
                                         bind it to a single frame port",
                                        port.name, kernel.name, channel.fifo
                                    )));
                                }
                                invoke.push_str(param);
                            }
                            invoke.push(')');
                        }
                    }
                }
                AiePortKind::Scalar {
                    ctype,
                    width,
                    value,
                } => match value {
                    ArgSource::Name(arg) => {
                        let ty = rtp_type(ctype, *width)?;
                        let rtp = self.graph.scalar_name(&kernel.name, arg, self.inputs)?;
                        invoke.push_str(self.rtp(rtp, Some(ty), &name));
                    }
                    ArgSource::Literal(value) => {
                        let _ = write!(invoke, "tapa::aie::bits{{{:#x}ULL}}", value.value);
                    }
                },
                AiePortKind::Memory(memory) => {
                    let mut sep = "std::make_tuple(";
                    let labels = ["read_addr", "read_data", "write", "write_resp"];
                    for (label, channel) in labels.into_iter().zip(memory.channels()) {
                        invoke.push_str(sep);
                        sep = ", ";
                        invoke.push_str(if let Some(channel) = channel {
                            let what = format_args!("{name}.{label}");
                            self.stream(what, channel, None)?.0
                        } else {
                            "nullptr"
                        });
                    }
                    invoke.push(')');
                }
            }
        }
        invoke.push_str(");\n");
        self.finish(frames, invoke, &reports, &release)
    }
}

/// ADF direction, member prefix, owner name and array subscript.
/// Connections, buffer placement and diagnostics reuse this exact address.
#[derive(Clone, Copy)]
struct Pin<'s>(PortDir, char, &'s String, usize);

impl Display for Pin<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(dir, prefix, name, index) = *self;
        let end = if dir == Input { "in" } else { "out" };
        write!(f, "{prefix}_{name}.{end}[{index}]")
    }
}

/// Each stream connects one producer and one consumer. Kernels and
/// external interfaces claim their ends before any nets are emitted.
struct Connection<'a> {
    stream: &'a AieStream,
    producer: Option<Pin<'a>>,
    consumer: Option<Pin<'a>>,
    /// A frame at either end selects a buffer connection.
    frame: bool,
    /// One checked transfer size for both the NoC burst and simulator.
    gmio_words: Option<u32>,
}

impl<'a> Connection<'a> {
    /// A graph input is a producer and exposes its output to the kernel.
    fn interface(&self) -> Option<(&'static str, Pin<'a>)> {
        let port = |dir, prefix| Pin(dir, prefix, &self.stream.name, 0);
        Some(match self.stream.kind {
            AieStreamKind::Net { .. } => return None,
            AieStreamKind::Plio { input: true, .. } => ("input_plio", port(Output, 'p')),
            AieStreamKind::Plio { input: false, .. } => ("output_plio", port(Input, 'p')),
            AieStreamKind::Gmio { input: true } => ("input_gmio", port(Output, 'g')),
            AieStreamKind::Gmio { input: false } => ("output_gmio", port(Input, 'g')),
        })
    }

    fn bind(&mut self, port @ Pin(dir, ..): Pin<'a>, frame: bool) -> Result<()> {
        let (slot, role) = match dir {
            Input => (&mut self.consumer, "consumers"),
            Output => (&mut self.producer, "producers"),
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

/// The ADF graph, with kernels and interface bindings in declaration order.
/// Simulation packages also replay scalar bindings and drive GMIO frames.
#[derive(Template)]
#[template(path = "aie_graph.cpp.j2", blocks = ["header", "body"], escape = "none")]
struct AdfGraph<'s> {
    options: &'s GraphOptions<'s>,
    run_forever: bool,
    freq: String,
    connections: Vec<Connection<'s>>,
    drain: bool,
    kernels: Vec<(&'s AieKernel, KernelPorts<'s>)>,
    /// The simulation entry point writes each runtime parameter in graph order.
    runtime_parameters: Vec<ScalarArg>,
}

impl AdfGraph<'_> {
    /// XRT reads the leading argument index. Kernel order and the ADF
    /// input index distinguish every use, including repeated arguments.
    fn scalar_name(&mut self, kernel: &str, arg: &str, input: usize) -> Result<String> {
        let Some(&index) = self.options.rtp_args.get(arg) else {
            return Err(XilinxError::AieGraph(format!(
                "the AI Engine kernel `{kernel}` reads `{arg}`, which is not a scalar argument \
                 of the PL kernel"
            )));
        };
        if self.options.sim_cycles.is_some() {
            self.runtime_parameters.push(ScalarArg {
                index,
                name: arg.to_owned(),
            });
        }
        Ok(format!("rtp_{index}_{}_{input}", self.kernels.len()))
    }

    fn scalar_inputs(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.kernels
            .iter()
            .flat_map(|(_, ports)| &ports.parameters)
            .filter_map(|(name, _, ty)| ty.map(|ty| (name.as_ref(), ty)))
    }

    /// GMIO name, direction and transfer size in declaration order.
    fn gmios(&self) -> impl Iterator<Item = (&str, bool, u32)> {
        self.connections.iter().filter_map(|channel| {
            let words = channel.gmio_words?;
            let input = matches!(channel.stream.kind, AieStreamKind::Gmio { input: true });
            Some((channel.stream.name.as_str(), input, words))
        })
    }

    fn has_gmio_input(&self) -> bool {
        self.gmios().any(|(_, input, _)| input)
    }

    /// A PLIO streams one beat at a time. A GMIO transfers whole frames.
    fn bind_external(&mut self) -> Result<()> {
        for connection in &mut self.connections {
            let Some((_, port)) = connection.interface() else {
                continue;
            };
            let stream = connection.stream;
            let name = &stream.name;
            if let AieStreamKind::Plio { width, .. } = stream.kind {
                if !PLIO_WIDTHS.contains(&width) {
                    return Err(XilinxError::AieGraph(format!(
                        "PLIO `{name}` has unsupported width {width}, expected 32, 64 or 128"
                    )));
                }
            } else {
                let words = stream
                    .frame_words()
                    .map_err(|err| XilinxError::AieGraph(err.0))?
                    .unwrap_or(stream.words);
                connection.gmio_words = Some(words);
            }
            connection.bind(port, connection.gmio_words.is_some())?;
        }

        // All external ports must be bound before checking for missing endpoints.
        for connection in &self.connections {
            if connection.producer.is_none() || connection.consumer.is_none() {
                return Err(XilinxError::AieGraph(format!(
                    "AI Engine stream `{}` lacks a producer or a consumer",
                    connection.stream.fifo
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use tapa_ir::aie::package::AieTile;
    use tapa_ir::{AieKernelPort, WireValue};

    fn streams(input: bool, streams: Vec<usize>, frame: Option<u32>) -> AiePortKind {
        AiePortKind::Streams {
            input,
            channels: match streams.as_slice() {
                [stream] => AieChannels::Single {
                    stream: *stream,
                    count: None,
                },
                _ => AieChannels::Array(streams),
            },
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

    pub fn kernel(task: &str) -> AieKernel {
        AieKernel {
            name: format!("{task}_0"),
            task: task.into(),
            call: task.into(),
            ports: Vec::new(),
            location: None,
            stack_bytes: None,
            ordered: false,
        }
    }

    fn channel(name: &str, kind: AieStreamKind, words: u32) -> AieStream {
        AieStream {
            name: name.into(),
            fifo: name.into(),
            words,
            frame: None,
            kind,
            ring: None,
        }
    }

    fn plio(name: &str, input: bool, width: u32) -> AieStream {
        channel(name, AieStreamKind::Plio { input, width }, width / 32)
    }

    fn source(task: &str) -> KernelSource {
        KernelSource {
            tu: "design.cpp".into(),
            defines: vec![format!("TAPA_TASK_DEF_{task}")],
        }
    }

    /// PL → `Fan` (a frame in, two channels out) → `Join` (runtime `n`,
    /// constant `k`) → PL; `Join` is pinned.
    fn partition() -> AiePartition {
        let net = |name| channel(name, AieStreamKind::Net { depth_words: 32 }, 4);
        AiePartition {
            kernels: vec![
                AieKernel {
                    ports: vec![
                        port("in", streams(true, vec![0], Some(64))),
                        port("out", streams(false, vec![1, 2], None)),
                    ],
                    ..kernel("Fan")
                },
                AieKernel {
                    call: "Join<2>".into(),
                    ports: vec![
                        port("in", streams(true, vec![1, 2], None)),
                        port("c", streams(false, vec![3], None)),
                        port(
                            "n",
                            AiePortKind::Scalar {
                                ctype: "uint64_t".into(),
                                width: 64,
                                value: ArgSource::Name("n".into()),
                            },
                        ),
                        port(
                            "k",
                            AiePortKind::Scalar {
                                ctype: "int".into(),
                                width: 32,
                                value: ArgSource::Literal(WireValue {
                                    width: 32,
                                    value: 3,
                                }),
                            },
                        ),
                    ],
                    location: Some(AieTile { column: 10, row: 1 }),
                    stack_bytes: Some(100),
                    ordered: true,
                    ..kernel("Join")
                },
            ],
            streams: vec![
                plio("a_q", true, 128),
                net("fan"),
                net("fan_1"),
                plio("c_q", false, 128),
            ],
            run_forever: false,
            pl_less: false,
        }
    }

    #[test]
    fn a_memory_port_takes_one_adf_port_per_channel_its_body_uses() {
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
                ports: vec![port("mem", AiePortKind::Memory(memory))],
                ordered: true,
                ..kernel("Scale")
            }],
            streams: vec![
                plio("Scale_0_mem_read_addr", false, 128),
                plio("Scale_0_mem_read_data", true, 32),
            ],
            run_forever: false,
            pl_less: false,
        };
        let options = GraphOptions {
            sources: BTreeMap::from([("Scale".into(), source("Scale"))]),
            ..GraphOptions::default()
        };
        let files = render_graph(&partition, &options).expect("render").files;
        assert!(
            files["kernels/Scale_0.cc"].contains(
                "void tapa_aie_Scale_0(output_stream<int32>* tapa_arg0 /* mem.read_addr */, \
                 input_stream<int32>* tapa_arg1 /* mem.read_data */) {\n  \
                 tapa::aie::invoke(::Scale, std::make_tuple(tapa_arg0, tapa_arg1, \
                 nullptr, nullptr));\n}\n"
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

    fn graph_options(sim_cycles: Option<u64>, pl_control: bool) -> GraphOptions<'static> {
        GraphOptions {
            sources: BTreeMap::from([
                ("Fan".into(), source("Fan")),
                ("Join".into(), source("Join")),
            ]),
            rtp_args: BTreeMap::from([("n", 3)]),
            plio_mhz: Some(312.5),
            pl_control,
            sim_cycles,
        }
    }

    fn render_with_control(
        partition: &AiePartition,
        sim_cycles: Option<u64>,
        pl_control: bool,
    ) -> GraphSources {
        render_graph(partition, &graph_options(sim_cycles, pl_control)).expect("render")
    }

    #[test]
    fn stream_bindings_must_name_one_existing_endpoint_per_direction() {
        let options = graph_options(None, false);
        for (input, channels, expected) in [
            (false, vec![99], "unknown stream 99"),
            (true, vec![99], "unknown stream 99"),
            (false, vec![1, 1], "two producers"),
            (true, vec![1, 1], "two consumers"),
            (false, vec![0, 1, 2], "two producers"),
            (true, vec![1, 2, 3], "two consumers"),
        ] {
            let mut graph = partition();
            let port = if input {
                &mut graph.kernels[1].ports[0]
            } else {
                &mut graph.kernels[0].ports[1]
            };
            port.kind = streams(input, channels, None);
            let error = graph.stream_endpoints().expect_err("invalid kernel end");
            assert!(error.0.contains(expected), "{error}");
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

    fn render(sim_cycles: Option<u64>) -> GraphSources {
        render_with_control(&partition(), sim_cycles, false)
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
             tapa::aie::invoke(::Join<2>, std::make_tuple(tapa_arg0, tapa_arg1), tapa_arg2, \
             tapa_arg3, tapa::aie::bits{0x3ULL});\n}\n"
        );
        // A generated header here would shadow the user's <kernels.h>.
        assert!(!files.contains_key("kernels.h"));
        assert!(files["graph.cpp"].contains(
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
        for call in ["local::Fan", "::local::Fan"] {
            graph.kernels[0].call = call.into();
            let files = render_with_control(&graph, None, false).files;
            assert!(files["kernels/Fan_0.cc"]
                .contains("void tapa_aie_Fan_0() {\n  tapa::aie::invoke(::local::Fan);\n}"));
        }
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
            "adf::connect<adf::parameter>(rtp_3_1_2, adf::async(k_Join_0.in[2]));",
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
    fn a_boolean_alias_keeps_its_byte_transport_with_one_control_bit() {
        let render = |width| {
            let mut part = partition();
            part.kernels[1].ports[2].kind = AiePortKind::Scalar {
                ctype: "Gate".into(),
                width,
                value: ArgSource::Name("n".into()),
            };
            render_with_control(&part, Some(0), false).files
        };
        assert_eq!(render(1), render(8));
    }

    #[test]
    fn simulator_main_reads_every_runtime_parameter_at_run_time() {
        let sources = render(Some(0));
        let graph = &sources.files["graph.cpp"];
        assert!(graph.contains(
            "static T tapa_scalar(std::istream& rtp) {\n  \
             uint64_t bits = 0;\n  rtp >> bits;\n  T value;\n  \
             std::memcpy(&value, &bits, sizeof value);\n  return value;\n}"
        ));
        assert!(graph.contains(
            "  std::ifstream rtp(\"rtp.txt\");\n  \
             tapa_aie.update(tapa_aie.rtp_3_1_2, tapa_scalar<uint64>(rtp));\n  \
             tapa_aie.run(1);\n  tapa_aie.end();"
        ));
        assert!(
            matches!(&sources.runtime_parameters[..], [arg] if arg.index == 3 && arg.name == "n")
        );
        let err = render_graph(
            &partition(),
            &GraphOptions {
                sim_cycles: Some(0),
                ..GraphOptions::default()
            },
        )
        .expect_err("no source and no argument");
        assert!(err.to_string().contains("no translation unit"), "{err}");
    }

    fn frame_pass() -> (AiePartition, GraphOptions<'static>) {
        let gmio = |name, input| AieStream {
            frame: Some(16),
            ..channel(name, AieStreamKind::Gmio { input }, 4)
        };
        let partition = AiePartition {
            kernels: vec![AieKernel {
                ports: vec![
                    port("in", streams(true, vec![0], Some(16))),
                    port("out", streams(false, vec![1], Some(16))),
                ],
                ..kernel("Pass")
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
            ..GraphOptions::default()
        };
        (partition, options)
    }

    #[test]
    fn a_gmio_feeds_a_frame_buffer_and_its_writer_reports_and_drains_the_frames() {
        let (mut partition, mut options) = frame_pass();
        let call = "tapa_arg0<tapa_frames0, tapa_argx1>";
        partition.kernels[0].call = call.into();
        options.sim_cycles = Some(0);
        let files = render_graph(&partition, &options).expect("render").files;
        let graph = &files["graph.cpp"];
        for line in [
            "g_src = adf::input_gmio::create(\"src\", 256, 1000);",
            "adf::connect n_src(g_src.out[0], k_Pass_0.in[0]);",
            "adf::connect<adf::parameter>(adf::async(k_Pass_0.inout[0]), frames_dst);",
            "adf::connect<adf::parameter>(drain_Pass_0, adf::async(k_Pass_0.in[1]));",
            "tapa_aie.update(tapa_aie.drain_Pass_0, 0);",
            "std::thread(&TapaOutput::drain, &out).detach();",
            "out.post(expected);",
            "tapa_aie.read(count, frames);",
            "tapa_feed(tapa_aie.g_src, \"data/src.txt\", 64);\n  \
             TapaOutput out_dst{tapa_aie.g_dst, tapa_aie.frames_dst, \"dst\", \"data/dst.txt\", 64};\n  \
             start(out_dst);\n  tapa_aie.run(1);\n  tapa_aie.wait();\n  out_dst.finish();",
        ] {
            assert!(graph.contains(line), "{line}\n{graph}");
        }
        let kernel = &files["kernels/Pass_0.cc"];
        assert!(
            kernel.contains(
                "tapa::aie::output_frame<int32, 64>& tapa_argxx1 /* out */, \
                 int32 tapa_argxx2 /* drain */, int32 & tapa_argxx3 /* frames of dst */) {\n  \
                 if (tapa_argxx2 != 0) {\n    tapa_argxx1.acquire();\n    tapa_argxx1.release();\n    \
                 return;\n  }\n  \
                 int32 tapa_framesx0 = 0;\n  \
                 tapa::aie::invoke(::tapa_arg0<tapa_frames0, tapa_argx1>, tapa_argxx0, \
                 std::tuple<decltype(tapa_argxx1), int32*>{tapa_argxx1, &tapa_framesx0});\n  \
                 tapa_argxx3 = tapa_framesx0;\n}"
            ),
            "{kernel}"
        );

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
        assert!(graph.contains("\"data/dst.txt\", 1073741824};"));
        assert!(graph.contains("size_t words;"));
        assert!(graph.contains("const size_t bytes = expected * words * 4;"));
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
    fn wrappers_avoid_the_xrt_graph_and_the_tasks_they_call() {
        let mut part = partition();
        part.kernels[0].name = "forever".into();
        part.kernels[1].name = "kernel_forever".into();
        let forever = "tapa_aie_forever";
        for (graph, call, wrapper) in [
            ("tapa_aie", "Fan", forever),
            ("tapa_aie", "lib::tapa_aie_forever", forever),
            ("tapa_aie", "Fan<lib::tapa_aie_forever>", forever),
            ("tapa_aie", "::tapa_aie_forever::Fan", "tapa_kernel_forever"),
            (
                "tapa_aie",
                "Fan<tapa_aie_forever, tapa_kernel_forever, tapa_entry_forever>",
                "tapa_entryx_forever",
            ),
            ("tapa_aie", "tapa_aie_forever<int>", forever),
            ("tapa_aie", forever, "tapa_kernel_forever"),
            (forever, "Fan", "tapa_kernel_forever"),
            (forever, "tapa_kernel_forever", "tapa_entry_forever"),
        ] {
            part.run_forever = graph == forever;
            part.kernels[0].call = call.into();
            let files = render_with_control(&part, None, true).files;
            let source = &files["graph.cpp"];
            let declaration = format!("TapaAieGraph {graph};");
            assert!(source.contains(&declaration), "{source}");
            for (name, function) in [
                ("forever", wrapper),
                ("kernel_forever", "tapa_aie_kernel_forever"),
            ] {
                let signature = format!("void {function}(");
                let body = &files[&format!("kernels/{name}.cc")];
                assert!(source.contains(&signature), "{signature}");
                assert!(body.contains(&signature), "{body}");
                let create = format!("k_{name} = adf::kernel::create({function});");
                assert!(source.contains(&create), "{source}");
            }
        }
    }

    #[test]
    fn runtime_integer_aliases_can_contain_double() {
        // tapacc preserves aliases of tapa::u<64> but expands aliases of double.
        assert_eq!(
            rtp_type("double_count", 64).expect("integer alias"),
            rtp_type("Count", 64).expect("integer alias")
        );
        for ty in ["double", "const double", "long double"] {
            rtp_type(ty, 64).expect_err("unsupported floating point");
        }
    }

    #[test]
    fn repeated_scalar_uses_have_distinct_adf_input_addresses() {
        let mut part = partition();
        part.kernels[0].name = "A".into();
        part.kernels[1].name = "A_B".into();
        let scalar = part.kernels[1].ports[2].kind.clone();
        for name in ["B_n", "B_n_2"] {
            part.kernels[0].ports.push(port(name, scalar.clone()));
        }
        let sources = render_with_control(&part, Some(0), false);
        let graph = &sources.files["graph.cpp"];
        for (name, input) in [
            ("rtp_3_0_1", "A.in[1]"),
            ("rtp_3_0_2", "A.in[2]"),
            ("rtp_3_1_2", "A_B.in[2]"),
        ] {
            assert!(
                graph.contains(&format!("({name}, adf::async(k_{input}));")),
                "{graph}"
            );
            assert!(
                graph.contains(&format!(
                    "tapa_aie.update(tapa_aie.{name}, tapa_scalar<uint64>(rtp))"
                )),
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
        let runtime = |arg: &str| AiePortKind::Scalar {
            ctype: "int".into(),
            width: 32,
            value: ArgSource::Name(arg.into()),
        };
        let names = ["in", "out", "a", "a_0", "tapa_drain", "frames_out"];
        let (mut partition, mut options) = frame_pass();
        partition.kernels[0].ports.extend([
            port(names[2], streams(true, vec![2, 3], None)),
            port(names[3], streams(true, vec![4], None)),
            port(names[4], runtime("k")),
            port(names[5], runtime("m")),
        ]);
        partition
            .streams
            .extend(["a0", "a1", "x"].map(|name| plio(name, true, 128)));
        options.rtp_args = BTreeMap::from([("k", 0), ("m", 1)]);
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
        let ring = |name, fifo: &str, input, frame, role| AieStream {
            fifo: fifo.into(),
            frame,
            ring: Some(role),
            ..plio(name, input, 32)
        };
        let (mut partition, mut options) = frame_pass();
        partition.streams = vec![
            ring("src_plio", "src", true, Some(16), RingPlio::Frames),
            ring("dst_plio", "dst", false, Some(16), RingPlio::Frames),
            ring("dst_count", "dst", false, None, RingPlio::Count),
        ];
        options.pl_control = true;
        let AiePortKind::Streams {
            channels: AieChannels::Single { count, .. },
            ..
        } = &mut partition.kernels[0].ports[1].kind
        else {
            unreachable!()
        };
        *count = Some(2);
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
                 tapa::aie::invoke(::Pass, tapa_arg0, std::tuple<decltype(tapa_arg1), int32*>{tapa_arg1, &tapa_frames0});\n  \
                 writeincr(tapa_arg2, tapa_frames0, true);\n}"
            ),
            "{kernel}"
        );
    }
}
