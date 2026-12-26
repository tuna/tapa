//! The ADF sources of an [`AiePartition`]: `graph.cpp`, `kernels.h`, and
//! one kernel wrapper per kernel under `kernels/`.
//!
//! Every ADF port TAPA generates carries 32-bit words; `tapa/aie/tapa.h`
//! reads each element as its own type, so the graph never needs the user's
//! element types. A kernel wrapper includes the rewritten translation unit
//! that defines its task, with that task's guard defined, and calls the task
//! through `tapa::aie::invoke`, which builds each parameter from its ADF port.
//! Invoke-site constants are compiled into the wrapper.

use std::collections::BTreeMap;
use std::fmt::{Arguments, Display, Write as _};

pub(super) use tapa_ir::aie::package::graph_instance;
use tapa_ir::aie::package::{ScalarArg, GMIO_FRAMES_FILE};
use tapa_ir::aie::PLIO_WIDTHS;
use tapa_ir::port::rtl_identifier;
use tapa_ir::{
    AieKernel, AiePartition, AiePortKind, AieStream, AieStreamKind, RingPlio, ScalarBinding,
};
use tapa_protocol::PortDir::{self, Input, Output};

use super::pl_control::{INPUT_PLIO, OUTPUT_PLIO};
use crate::error::{Result, XilinxError};

/// A wrapper can clash with the graph and the global task it calls.
/// Disjoint prefixes keep all candidates unique across instances.
pub(super) fn wrapper_names<'a>(
    run_forever: bool,
    name: &'a str,
    call: Option<&'a str>,
) -> (String, impl Iterator<Item = String> + 'a) {
    let primary = format!("tapa_aie_{name}");
    let graph_clash = primary == graph_instance(run_forever);
    let call = call.map(|f| f.trim_start_matches("::"));
    // A packet controller lacks the C++ task name, so try every possible
    // alias. With the task known, only the first free alias can be used.
    let count = call.map_or(2, |f| usize::from(graph_clash || f == primary));
    let alternatives = std::iter::once("tapa_kernel_")
        .chain(graph_clash.then_some("tapa_entry_"))
        .map(move |prefix| [prefix, name].concat())
        .filter(move |symbol| call != Some(symbol))
        .take(count);
    (primary, alternatives)
}

fn kernel_function(run_forever: bool, kernel: &AieKernel) -> String {
    let (primary, mut aliases) = wrapper_names(run_forever, &kernel.name, Some(&kernel.call));
    aliases.next().unwrap_or(primary)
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
/// simulator runs in: one line per [`GraphSources::runtime_parameters`] entry,
/// in order, holding the value's bits as a decimal 64-bit integer.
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

/// The generated files and the host arguments their entry point reads.
#[derive(Debug)]
pub struct GraphSources {
    pub files: BTreeMap<String, String>,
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
        counts: BTreeMap::new(),
        drain: false,
        kernels: Vec::with_capacity(partition.kernels.len()),
        rtp_names: BTreeMap::new(),
        runtime_parameters: Vec::new(),
    };
    for (index, stream) in partition.streams.iter().enumerate() {
        if options.pl_control && matches!(stream.name.as_str(), INPUT_PLIO | OUTPUT_PLIO) {
            return Err(XilinxError::AieGraph(format!(
                "`{}` is reserved for PL graph control",
                stream.name
            )));
        }
        if stream.ring == Some(RingPlio::Count) {
            graph.counts.entry(&stream.fifo).or_insert(index);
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

    let mut files = BTreeMap::new();
    let mut decls = String::from(
        "// Generated by TAPA: the AI Engine kernels of this design.\n\
         #pragma once\n\n#include <adf.h>\n#include <tapa/aie/frame.h>\n\n",
    );
    for kernel in &partition.kernels {
        let (signature, body) = kernel_wrapper(kernel, &mut graph)?;
        let _ = writeln!(decls, "{signature};");
        let source = options.sources.get(&kernel.task).ok_or_else(|| {
            XilinxError::AieGraph(format!(
                "no translation unit defines the AI Engine task `{}`",
                kernel.task
            ))
        })?;
        files.insert(
            format!("kernels/{}.cc", kernel.name),
            kernel_source(kernel, source, &signature, &body),
        );
    }
    files.insert("kernels.h".to_string(), decls);
    graph.bind_external()?;
    let source =
        askama::Template::render(&graph).map_err(|e| XilinxError::Template(e.to_string()))?;
    files.insert("graph.cpp".to_string(), source);
    Ok(GraphSources {
        files,
        runtime_parameters: graph.runtime_parameters,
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
        // A bool alias may have any spelling. Its control bit travels
        // in the same byte the host supplies for the scalar.
        (_, 8 | 1) if unsigned => "uint8",
        (_, 8 | 1) => "int8",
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
struct KernelParams<'a> {
    kernel: &'a AieKernel,
    /// ADF numbers inputs, outputs and inouts separately in declaration order.
    inputs: usize,
    outputs: usize,
    signature: String,
    arguments: usize,
    ports: KernelPorts<'a>,
}

/// Only these bindings survive the wrapper, for ADF declarations and routing.
#[derive(Default)]
struct KernelPorts<'a> {
    /// Graph inputs in declaration order, with ADF port index and PL placement.
    /// Only the unpinned int32 drain flag has no runtime scalar type.
    parameters: Vec<(Box<str>, usize, Option<&'static str>)>,
    /// Each output frame count gets the next ADF inout port.
    counts: Vec<String>,
    /// Only external frame buffers can be pinned to their kernel.
    pins: Vec<Pin<'a>>,
}

impl<'a> KernelParams<'a> {
    fn parameter(&mut self, rtp: String, ty: Option<&'static str>, what: &str) -> &str {
        self.ports.parameters.push((rtp.into(), self.inputs, ty));
        self.inputs += 1;
        self.push(ty.unwrap_or("int32"), what)
    }

    /// Borrow the parameter name from its declaration for the call site.
    fn push(&mut self, ty: impl Display, what: impl Display) -> &str {
        let index = self.arguments;
        let sep = if index == 0 { "" } else { ", " };
        self.arguments += 1;
        let _ = write!(self.signature, "{sep}{ty} ");
        let start = self.signature.len();
        let _ = write!(self.signature, "tapa_arg{index}");
        let end = self.signature.len();
        let _ = write!(self.signature, " /* {what} */");
        &self.signature[start..end]
    }

    /// Declare and connect one channel together so that wrapper and ADF
    /// port order cannot drift. A shared buffer stays where the compiler
    /// puts it. Pinning it to both kernels would ask for two locations.
    fn stream(
        &mut self,
        graph: &mut AdfGraph<'a>,
        what: impl Display,
        stream: usize,
        input: bool,
        words: Option<u32>,
    ) -> Result<(&str, &'a AieStream)> {
        let connection = graph.connections.get_mut(stream).ok_or_else(|| {
            XilinxError::AieGraph(format!(
                "AI Engine kernel `{}` refers to unknown stream {stream}",
                self.kernel.name
            ))
        })?;
        let (ty, dir, index) = if input {
            ("input", Input, &mut self.inputs)
        } else {
            ("output", Output, &mut self.outputs)
        };
        let port = Pin::Kernel(self.kernel, dir, *index);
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
        let param = match words {
            Some(n) => self.push(format_args!("tapa::aie::{ty}_frame<int32, {n}>&"), what),
            None => self.push(format_args!("{ty}_stream<int32>*"), what),
        };
        Ok((param, connection.stream))
    }

    /// Finish the wrapper in ADF parameter order. Declare each frame
    /// report together with the code that writes it after the task runs.
    fn finish(
        mut self,
        graph: &mut AdfGraph<'a>,
        invoke: &str,
        reports: &[(&AieStream, String, String)],
    ) -> Result<(String, String)> {
        let mut body = String::new();
        // Every output GMIO leaves a transfer posted. On the host's drain
        // run, skip the task and release one frame to retire each transfer.
        if graph.drain {
            let drain = self.parameter(format!("drain_{}", self.kernel.name), None, "drain");
            let _ = writeln!(body, "  if ({drain} != 0) {{");
            for (_, frame, _) in reports {
                let _ = writeln!(body, "    {frame}.acquire();\n    {frame}.release();");
            }
            body.push_str("    return;\n  }\n");
        }
        for (_, _, local) in reports {
            let _ = writeln!(body, "  int32 {local} = 0;");
        }
        body.push_str(invoke);

        for (stream, _, local) in reports {
            let what = format_args!("frames of {}", stream.name);
            if stream.ring == Some(RingPlio::Frames) {
                let fifo = &stream.fifo;
                let index = graph.counts.get(fifo.as_str()).ok_or_else(|| {
                    XilinxError::AieGraph(format!("the ring of `{fifo}` has no count PLIO"))
                })?;
                let (report, _) = self.stream(graph, what, *index, false, None)?;
                // TLAST releases the lone word without waiting for a second.
                let _ = writeln!(body, "  writeincr({report}, {local}, true);");
            } else {
                self.ports.counts.push(format!("frames_{}", stream.name));
                let report = self.push("int32 &", what);
                let _ = writeln!(body, "  {report} = {local};");
            }
        }
        self.signature.push(')');
        graph.kernels.push((self.kernel, self.ports));
        Ok((self.signature, body))
    }
}

/// One ADF kernel parameter per stream channel, frame or runtime scalar,
/// then the drain flag, then one frame count per GMIO or ring
/// the kernel writes.
fn kernel_wrapper<'a>(kernel: &'a AieKernel, graph: &mut AdfGraph<'a>) -> Result<(String, String)> {
    // Counts follow the output streams in parameter order. Keep each
    // counter with its frame until the trailing report ports are declared.
    let mut reports = Vec::new();
    let mut invoke = format!("  tapa::aie::invoke({}", kernel.call);
    let mut params = KernelParams {
        kernel,
        inputs: 0,
        outputs: 0,
        signature: format!("void {}(", kernel_function(graph.run_forever, kernel)),
        arguments: 0,
        ports: KernelPorts::default(),
    };
    for port in &kernel.ports {
        let name = rtl_identifier(&port.name);
        invoke.push_str(", ");
        match &port.kind {
            AiePortKind::Streams {
                input,
                streams,
                plural,
                ..
            } => {
                let words = port
                    .frame_words()
                    .map_err(|err| XilinxError::AieGraph(err.0))?;
                let mut append = |out: &mut String, what: Arguments<'_>, id| {
                    let (param, channel) = params.stream(graph, what, id, *input, words)?;
                    if *input || !channel.is_top_frame() {
                        out.push_str(param);
                    } else if *plural {
                        return Err(XilinxError::AieGraph(format!(
                            "the port `{}` of the AI Engine kernel `{}` writes the top's stream \
                             argument `{}` from a channel of an `ostreams` port; bind it to a single \
                             frame port",
                            port.name, kernel.name, channel.fifo
                        )));
                    } else {
                        let local = format!("tapa_frames{}", reports.len());
                        let _ = write!(out, "tapa::aie::count({param}, {local})");
                        reports.push((channel, param.to_owned(), local));
                    }
                    Ok(())
                };
                if *plural {
                    invoke.push_str("tapa::aie::pack(");
                    for (i, &id) in streams.iter().enumerate() {
                        if i > 0 {
                            invoke.push_str(", ");
                        }
                        append(&mut invoke, format_args!("{name}[{i}]"), id)?;
                    }
                    invoke.push(')');
                } else if let [id] = streams.as_slice() {
                    append(&mut invoke, format_args!("{name}"), *id)?;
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
                value,
            } => match value {
                ScalarBinding::Runtime(arg) => {
                    let ty = rtp_type(ctype, *width)?;
                    let rtp = graph.scalar_name(&kernel.name, &name, arg)?;
                    invoke.push_str(params.parameter(rtp, Some(ty), &name));
                }
                ScalarBinding::Constant(value) => {
                    let _ = write!(invoke, "tapa::aie::bits{{{:#x}ULL}}", value.value);
                }
            },
            AiePortKind::Memory(memory) => {
                // A write request and its data share one channel. Missing
                // channels have no parameter and pass nullptr to the task.
                let [address, data, write, response] = memory.channels();
                let mut sep = "tapa::aie::memory{";
                for (label, channel, count) in [
                    ("read_addr", address, 1),
                    ("read_data", data, 1),
                    ("write", write, 2),
                    ("write_resp", response, 1),
                ] {
                    let arg = if let Some((i, input)) = channel {
                        let what = format_args!("{name}.{label}");
                        params.stream(graph, what, i, input, None)?.0
                    } else {
                        "nullptr"
                    };
                    for _ in 0..count {
                        invoke.push_str(sep);
                        invoke.push_str(arg);
                        sep = ", ";
                    }
                }
                invoke.push('}');
            }
        }
    }
    invoke.push_str(");\n");
    params.finish(graph, &invoke, &reports)
}

fn kernel_source(kernel: &AieKernel, source: &KernelSource, signature: &str, body: &str) -> String {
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
    let _ = write!(
        out,
        "#include \"{}\"\n\n{signature} {{\n{body}}}\n",
        source.tu
    );
    out
}

/// Connections, buffer placements and diagnostics name the same ADF port.
#[derive(Clone, Copy)]
enum Pin<'s> {
    Kernel(&'s AieKernel, PortDir, usize),
    Plio(&'s AieStream, PortDir),
    Gmio(&'s AieStream, PortDir),
}

impl<'s> Pin<'s> {
    /// ADF direction, member prefix and owner, then the array subscript.
    fn address(self) -> (PortDir, char, &'s str, usize) {
        match self {
            Self::Kernel(kernel, dir, index) => (dir, 'k', &kernel.name, index),
            Self::Plio(stream, dir) => (dir, 'p', &stream.name, 0),
            Self::Gmio(stream, dir) => (dir, 'g', &stream.name, 0),
        }
    }
}

impl Display for Pin<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (dir, prefix, name, index) = self.address();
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
        let stream = self.stream;
        Some(match stream.kind {
            AieStreamKind::Net { .. } => return None,
            AieStreamKind::Plio { input: true, .. } => ("input_plio", Pin::Plio(stream, Output)),
            AieStreamKind::Plio { input: false, .. } => ("output_plio", Pin::Plio(stream, Input)),
            AieStreamKind::Gmio { input: true } => ("input_gmio", Pin::Gmio(stream, Output)),
            AieStreamKind::Gmio { input: false } => ("output_gmio", Pin::Gmio(stream, Input)),
        })
    }

    fn bind(&mut self, port: Pin<'a>, frame: bool) -> Result<()> {
        let (dir, ..) = port.address();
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
#[derive(askama::Template)]
#[template(path = "aie_graph.cpp.j2", escape = "none")]
struct AdfGraph<'s> {
    options: &'s GraphOptions,
    run_forever: bool,
    freq: String,
    connections: Vec<Connection<'s>>,
    counts: BTreeMap<&'s str, usize>,
    drain: bool,
    kernels: Vec<(&'s AieKernel, KernelPorts<'s>)>,
    /// Ordinals 1 through this value are taken for each base (1 is the bare name).
    rtp_names: BTreeMap<Box<str>, usize>,
    /// The simulation entry point writes each runtime parameter in graph order.
    runtime_parameters: Vec<ScalarArg>,
}

impl AdfGraph<'_> {
    /// Name and record a scalar in declaration order. The leading index
    /// identifies the host argument that supplies the value at runtime.
    fn scalar_name(&mut self, kernel: &str, port: &str, arg: &str) -> Result<String> {
        let Some(&index) = self.options.rtp_args.get(arg) else {
            return Err(XilinxError::AieGraph(format!(
                "the AI Engine kernel `{kernel}` reads `{arg}`, which is not a scalar argument \
                 of the PL kernel"
            )));
        };
        if self.options.sim.is_some() {
            self.runtime_parameters.push(ScalarArg {
                index,
                name: arg.to_owned(),
            });
        }
        // Kernel and port names can both contain underscores. Keep the argument
        // index intact when disambiguating, including an already taken suffix.
        let mut name = format!("rtp_{index}_{kernel}_{port}");
        let base_len = name.len();
        while let Some(ordinal) = self.rtp_names.get_mut(&name[..base_len]) {
            *ordinal += 1;
            name.truncate(base_len);
            let _ = write!(name, "_{ordinal}");
            if !self.rtp_names.contains_key(name.as_str()) {
                break;
            }
        }
        self.rtp_names.insert(name.as_str().into(), 1);
        Ok(name)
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
mod tests {
    use super::*;

    use tapa_ir::aie::package::AieTile;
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

    fn kernel(task: &str) -> AieKernel {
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
    fn a_boolean_alias_keeps_its_byte_transport_with_one_control_bit() {
        let render = |width| {
            let mut part = partition();
            part.kernels[1].ports[2].kind = AiePortKind::Scalar {
                ctype: "Gate".into(),
                width,
                value: ScalarBinding::Runtime("n".into()),
            };
            render_with_control(&part, Some(SimMain::default()), false).files
        };
        assert_eq!(render(1), render(8));
    }

    #[test]
    fn simulator_main_reads_every_runtime_parameter_at_run_time() {
        let sources = render(Some(SimMain { cycles: 0 }));
        let graph = &sources.files["graph.cpp"];
        assert!(graph.contains(
            "static T tapa_scalar(std::istream& rtp) {\n  \
             uint64_t bits = 0;\n  rtp >> bits;\n  T value;\n  \
             std::memcpy(&value, &bits, sizeof value);\n  return value;\n}"
        ));
        assert!(graph.contains(
            "  std::ifstream rtp(\"rtp.txt\");\n  \
             tapa_aie.update(tapa_aie.rtp_3_Join_0_n, tapa_scalar<uint64>(rtp));\n  \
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

    fn frame_pass() -> (AiePartition, GraphOptions) {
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
        options.sim = Some(SimMain::default());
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
                assert!(files["kernels.h"].contains(&signature), "{signature}");
                assert!(body.contains(&signature), "{body}");
                let create = format!("k_{name} = adf::kernel::create({function});");
                assert!(source.contains(&create), "{source}");
            }
        }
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
            value: ScalarBinding::Runtime(arg.into()),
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
        options.rtp_args = BTreeMap::from([("k".into(), 0), ("m".into(), 1)]);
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
