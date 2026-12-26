pub(crate) mod names;
pub mod verilator;
pub mod xsim;

use askama::Template;
use indexmap::IndexMap;
use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
pub(crate) use tapa_protocol::verilog::words as rtl_tokens;
use tapa_protocol::{verilog::modules, HlsPins, PortDir};

use crate::error::{CosimError, Result};
use crate::metadata::{
    memory_groups, normalized_scalar_bytes, scalar_words, ArgKind, ArgSpec, KernelSpec, Mode,
};

/// AXI-Lite channels as (testbench output, DUT acceptance).
/// Each offered transfer is held independently until its own rising edge.
const CONTROL_WRITE: [(&str, &str); 3] = [
    ("AWVALID", "AWREADY"),
    ("WVALID", "WREADY"),
    ("BREADY", "BVALID"),
];
const CONTROL_READ: [(&str, &str); 2] = [("ARVALID", "ARREADY"), ("RREADY", "RVALID")];

/// A folded spelling is usable only if every occurrence agrees. Keep
/// ambiguity distinct from absence for interface fallback.
fn unique_aliases<K: Eq + std::hash::Hash, V: Copy + Eq>(
    pairs: impl Iterator<Item = (K, V)>,
) -> HashMap<K, Option<V>> {
    let mut names = HashMap::with_capacity(pairs.size_hint().0);
    for (key, value) in pairs {
        let alias = names.entry(key).or_insert(Some(value));
        if *alias != Some(value) {
            *alias = None;
        }
    }
    names
}

/// Exact registers take priority. A handwritten slave may use another
/// case or swap the address suffix. Index only on a miss.
fn register_lookup(map: &HashMap<String, u32>) -> impl Fn(&ArgSpec, &str) -> Option<u32> + '_ {
    let index =
        LazyCell::new(|| unique_aliases(map.iter().map(|(k, &v)| (k.to_ascii_lowercase(), v))));
    move |arg, key| {
        if map.is_empty() {
            return None;
        }
        let get = |name: &str| {
            map.get(name)
                .copied()
                .or_else(|| index.get(&name.to_ascii_lowercase()).copied().flatten())
        };
        match arg.kind {
            ArgKind::Mmap { .. } => get(key).or_else(|| get(&arg.name)),
            ArgKind::Scalar { .. } => get(key).or_else(|| get(&format!("{}_offset", arg.name))),
            ArgKind::Stream { .. } => None,
        }
    }
}

/// Inspect only the DUT, once, for both simulation backends. HLS writes
/// both ANSI headers and old-style direction declarations after the header.
#[derive(Default)]
struct Dut<'src> {
    ports: IndexMap<&'src str, (tapa_protocol::verilog::PinWidth<'src>, Option<PortDir>)>,
    parameters: HashMap<&'src str, tapa_protocol::verilog::ParameterDefault>,
}

fn comment_or_string(word: &str) -> bool {
    word.len() > 1 && word.starts_with(['/', '"'])
}

fn code_tokens(src: &str) -> impl Iterator<Item = (&str, &str)> {
    rtl_tokens(src).filter(|(word, _)| !comment_or_string(word))
}

/// Hide comments and string literals while keeping byte offsets and line breaks
/// aligned with the source for edits to the staged Verilog.
pub(crate) fn rtl_code(src: &str) -> Cow<'_, str> {
    let mut masked = None;
    for (word, tail) in rtl_tokens(src).filter(|(word, _)| comment_or_string(word)) {
        let end = src.len() - tail.len();
        let bytes = masked.get_or_insert_with(|| src.as_bytes().to_vec());
        for byte in &mut bytes[end - word.len()..end] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
    }
    masked.map_or(Cow::Borrowed(src), |bytes| {
        Cow::Owned(String::from_utf8(bytes).expect("masked complete UTF-8 tokens"))
    })
}

impl<'src> Dut<'src> {
    fn read(spec: &KernelSpec) -> String {
        Self::find(
            spec.verilog_files
                .iter()
                .filter_map(|path| std::fs::read_to_string(path).ok()),
            &spec.top_name,
        )
    }

    fn find(files: impl IntoIterator<Item = String>, top: &str) -> String {
        for mut file in files.into_iter().filter(|text| text.contains(top)) {
            let Some((_, body)) = modules(&file).find(|(name, _)| *name == top) else {
                continue;
            };
            // Keep the file allocation for all borrowed names and expressions.
            let range = file.substr_range(body).unwrap();
            file.truncate(range.end);
            file.drain(..range.start);
            return file;
        }
        String::new()
    }

    fn parse(code: &'src str) -> Self {
        // A non-ANSI module can put a parameter after the port that uses it.
        let mut ports = IndexMap::default();
        let parameters = tapa_protocol::verilog::module_interface(code, |name, width, dir| {
            ports.entry(name).or_insert((width, dir));
        });
        Self { ports, parameters }
    }

    fn parameter(&self, name: &str) -> Option<u32> {
        Some(self.parameters.get(name)?.value())
    }

    fn pin_width(&self, name: &str) -> Option<tapa_protocol::verilog::PinWidth<'src>> {
        Some(self.ports.get(name.trim_start_matches('\\').trim_end())?.0)
    }

    fn width(&self, name: &str) -> Option<usize> {
        self.pin_width(name)?.bits(|key| self.parameter(key))
    }

    /// A ZIP records the element width. HLS may put a 96-bit element
    /// on a 128-bit master. Trust only unambiguous whole-byte pins.
    fn axi_data_width(&self, bus: &str) -> Result<Option<u32>> {
        let mut width = None;
        for suffix in ["_RDATA", "_WDATA"] {
            let name = [bus, suffix].concat();
            let Some(pin) = self.pin_width(&name) else {
                continue;
            };
            let bits = pin
                .bits(|key| self.parameters.get(key)?.checked())
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| n.is_multiple_of(8))
                .ok_or_else(|| {
                    CosimError::Metadata(format!(
                        "cannot resolve whole-byte width of HLS AXI data pin '{name}'"
                    ))
                })?;
            if let Some(previous) = width.replace(bits).filter(|&old| old != bits) {
                return Err(CosimError::Metadata(format!(
                    "conflicting HLS AXI data widths for '{bus}': RDATA is {previous} bits and WDATA is {bits} bits"
                )));
            }
        }
        Ok(width)
    }

    /// A primary needs one unambiguous three-pin group. A peek takes the
    /// first match for data and availability, even without a read strobe.
    /// Reuse the probe string across all candidates and stream arguments.
    fn fifo_aliases<'a>(
        &'a self,
        pins: &'a HlsPins<'a>,
        primaries: HashSet<(&'a str, bool)>,
    ) -> impl FnMut(&str, bool, bool) -> Option<&'src str> + 'a {
        let mut key = String::new();
        move |name, writes, peek| {
            let [data, status, transfer] = tapa_protocol::stream_ports(writes);
            let mut matches = names::fifo_names(name, peek)
                .filter_map(|stem| {
                    let base = if peek {
                        pins.peek(&stem)?
                    } else {
                        pins.fifo(&stem)
                    };
                    let mut find = |pin: &tapa_protocol::StreamPort| {
                        key.clear();
                        key.push_str(base);
                        key.push_str(pin.suffix);
                        let (&name, &(_, direction)) = self.ports.get_key_value(key.as_str())?;
                        (!pins.is_scalar(name)
                            && pins.reported_peek(name).is_none()
                            && (peek || direction == Some(pin.direction)))
                        .then_some(name)
                    };
                    let name = find(data)?;
                    find(status)?;
                    if !peek {
                        find(transfer)?;
                    }
                    name.strip_suffix(data.suffix)
                })
                .filter(|&base| !primaries.contains(&(base, writes)));
            let first = matches.next()?;
            (peek || matches.all(|other| other == first)).then_some(first)
        }
    }

    /// HLS adds an `EoT` bit to the exact payload. The host frame can have
    /// padding, so it cannot substitute for a scalar or symbolic RTL range.
    fn fifo_payload_bits(
        &self,
        top: &str,
        data: &str,
        peek: Option<&(String, String)>,
        capacity: usize,
    ) -> Result<usize> {
        let width = self
            .width(data)
            .filter(|width| *width >= 2)
            .ok_or_else(|| {
                CosimError::Metadata(format!(
                    "cannot resolve payload/EoT width of HLS stream port '{data}' in DUT '{top}'"
                ))
            })?;
        let bits = width - 1;
        if bits > capacity {
            return Err(CosimError::Metadata(format!(
                "HLS stream port '{data}' has {bits} payload bits, but its host frame holds only {capacity}"
            )));
        }
        if let Some((pin, _)) = peek {
            if self.width(pin) != Some(width) {
                return Err(CosimError::Metadata(format!(
                    "HLS peek port '{pin}' must match the {width}-bit stream port '{data}'"
                )));
            }
        }
        Ok(bits)
    }

    fn pins<'a>(
        &'a self,
        fifos: &tapa_ir::port::HlsFifos,
        mode: &Mode,
        controls: &'a [(&ArgSpec, Cow<'_, str>)],
    ) -> (HlsPins<'a>, HashSet<(&'a str, bool)>) {
        use crate::metadata::{StreamDir, StreamProtocol};
        if *mode == Mode::Vitis {
            return Default::default();
        }
        let streams: HashMap<_, _> = controls
            .iter()
            .enumerate()
            .filter_map(|(order, (arg, _))| {
                let ArgKind::Stream {
                    dir,
                    protocol: StreamProtocol::ApFifo,
                    ..
                } = &arg.kind
                else {
                    return None;
                };
                let name = arg.port.as_deref().unwrap_or(&arg.name);
                Some(((name, *dir == StreamDir::Out), order))
            })
            .collect();
        let pins = HlsPins::with_fifos(
            controls.iter().filter_map(|(arg, control)| match arg.kind {
                ArgKind::Stream { .. } => None,
                ArgKind::Mmap { .. } if arg.port.is_none() => Some((arg.name.as_str(), true)),
                ArgKind::Mmap { .. } | ArgKind::Scalar { .. } => Some((control.as_ref(), false)),
            }),
            self.ports.iter().map(|(&name, &(_, dir))| (name, dir)),
            |base, index, writes| {
                let order = |name: &str| streams.get(&(name, writes)).copied();
                match index {
                    Some(index) => order(&format!("{base}_{index}")),
                    None => {
                        order(base).or_else(|| order(&tapa_protocol::stream_port_name(base, "")))
                    }
                }
            },
            fifos
                .values()
                .flat_map(|fifo| tapa_protocol::fifo_pins(&fifo.primary, &fifo.peek, fifo.writes)),
        );
        let primaries = streams
            .into_keys()
            .map(|(name, writes)| (pins.fifo(name), writes))
            .collect();
        (pins, primaries)
    }

    fn direct_offset(&self, logical: &str, pins: &HlsPins<'_>) -> Result<String> {
        if let Some(pin) = pins.memory_offset(logical) {
            return Ok(pin.to_owned());
        }
        let name = pins.memory(logical);
        let [conventional, renamed] = match tapa_protocol::direct_offset_port(name, |pin| {
            !pins.is_scalar(pin) && self.ports.contains_key(pin)
        }) {
            Ok(pin) => return Ok(pin),
            Err(candidates) => candidates,
        };
        if let Some(alias) = pins.renamed_input(name) {
            return Ok(alias.to_owned());
        }
        if pins.scalar(&conventional).is_some() {
            return Err(CosimError::Metadata(format!(
                "the direct offset of mmap {name:?} has no unambiguous pin and {conventional:?} belongs to a scalar"
            )));
        }
        eprintln!(
            "frt-cosim: neither {conventional:?} nor {renamed:?} was found in the \
             packaged RTL; pinning {conventional:?}"
        );
        Ok(conventional)
    }
}

/// A package can contain unrelated control slaves. Prefer the module
/// instantiated in the top, then its conventional filename. Archive order
/// cannot determine which of two conflicting register maps is authoritative.
fn control_registers(spec: &KernelSpec, top: &str) -> Result<HashMap<String, u32>> {
    let candidates: Vec<_> = spec
        .verilog_files
        .iter()
        .filter_map(|path| {
            let file = path.file_name()?.to_str()?;
            (file.ends_with("_control_s_axi.v") || file.ends_with("s_axi_control.v"))
                .then_some((path, file))
        })
        .collect();
    let instances = LazyCell::new(|| {
        // Both Type inst (...) and Type #(...) inst (...) identify Type.
        let mut names = HashSet::new();
        let mut pair = ["", ""];
        for (word, _) in code_tokens(top) {
            let [module, instance] = pair;
            if word == "("
                && instance
                    .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '#' | '_' | '\\'))
            {
                names.insert(module.strip_prefix('\\').unwrap_or(module));
            }
            pair = [instance, word];
        }
        names
    });
    let expected = format!("{}_control_s_axi.v", spec.top_name);
    let (args, logical): (Vec<_>, Vec<_>) = spec
        .control_args()
        .filter(|(arg, _)| !matches!(arg.kind, ArgKind::Stream { .. }))
        .map(|(arg, pin)| (arg, pin.into_owned()))
        .unzip();
    let mut maps = Vec::new();
    for &(path, file) in &candidates {
        let text = std::fs::read_to_string(path)?;
        // One file with one module needs no instance index. Retain its
        // preamble because HLS can describe registers in comments.
        let declared: Vec<_> = modules(&text).collect();
        let shared = declared.len() > 1;
        let mut matched = declared
            .iter()
            .filter(|(name, _)| (shared || candidates.len() > 1) && instances.contains(name));
        let first = matched.next();
        let scope = first
            .filter(|_| shared && matched.next().is_none())
            .map_or(text.as_str(), |(_, body)| *body);
        let rank = (first.is_some(), first.is_none() && file == expected);
        // A helper's uncertain map is irrelevant when the top selects
        // a different slave. Direct HLS pins need no register map.
        let bindings = if spec.mode == Mode::Hls {
            Ok(tapa_protocol::control_register_bindings(scope, &logical))
        } else {
            tapa_protocol::try_control_register_bindings(scope, &logical)
                .map_err(|message| format!("{file:?}: {message}"))
        };
        maps.push((rank, file, bindings));
    }
    maps.sort_unstable_by_key(|&(rank, file, _)| (rank, file));
    let Some((rank, file, registers)) = maps.pop() else {
        return Ok(HashMap::new());
    };
    if let Some((_, other, map)) = maps
        .iter()
        .find(|(priority, _, map)| *priority == rank && *map != registers)
    {
        let reason = registers
            .as_ref()
            .and(map.as_ref())
            .err()
            .map_or_else(String::new, |message| format!(" ({message})"));
        return Err(CosimError::Metadata(format!(
            "ambiguous control register maps for kernel {:?} in {other:?} and {file:?}{reason}",
            spec.top_name
        )));
    }

    // On a card XRT writes each argument at the offset `kernel.xml` gives it,
    // while the testbench writes it where the control slave decodes it, so a
    // package whose two disagree would pass cosimulation and fail on hardware.
    // Only what both state is compared: a stream has no register, a foreign
    // `kernel.xml` may give no offsets, and a hand-written slave may not name
    // every argument.
    let registers = registers
        .map_err(CosimError::Metadata)?
        .into_iter()
        .collect();
    {
        let lookup = register_lookup(&registers);
        for (arg, control) in args.into_iter().zip(logical) {
            let Some(declared) = arg.offset else { continue };
            let Some(decoded) = lookup(arg, &control) else {
                continue;
            };
            if declared != decoded {
                return Err(CosimError::Metadata(format!(
                    "kernel.xml places arg {:?} at register offset {declared:#x}, but the control \
                     slave decodes it at {decoded:#x}: on hardware XRT would write it to the wrong \
                     register",
                    arg.name
                )));
            }
        }
    }
    Ok(registers)
}

/// Vitis HLS can describe `M_AXI_GMEM` in XML and emit `m_axi_gmem` in
/// Verilog. Resolve explicit XML ports before both placement and rendering.
/// Exact spellings win. Only a unique match can establish different case.
pub(crate) fn resolve_interfaces(spec: &mut KernelSpec) -> Result<()> {
    let top = Dut::read(spec);
    spec.scalar_register_map = control_registers(spec, &top)?;
    let dut = Dut::parse(&top);
    let aliases = unique_aliases(dut.ports.keys().filter_map(|pin| {
        let (base, suffix) = pin.rsplit_once('_')?;
        matches!(suffix, "ARADDR" | "TDATA").then(|| ((suffix, base.to_ascii_lowercase()), base))
    }));
    for arg in &mut spec.args {
        let Some(port) = &mut arg.port else { continue };
        let (prefix, suffix) = match arg.kind {
            ArgKind::Mmap { .. } => (tapa_protocol::M_AXI_PREFIX, "ARADDR"),
            ArgKind::Stream { .. } => ("", "TDATA"),
            ArgKind::Scalar { .. } => continue,
        };
        // Ambiguous aliases leave the XML spelling alone, including exact pins.
        match aliases.get(&(suffix, port.to_ascii_lowercase())) {
            Some(Some(base)) => (*base).clone_into(port),
            // Some foreign XML labels have no matching interface. Retain
            // the conventional name only if that pin exists on the DUT.
            None if dut
                .ports
                .contains_key(format!("{prefix}{}_{suffix}", arg.name).as_str()) =>
            {
                arg.port = None;
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Default)]
struct Arguments<'a> {
    highest_register: u32,
    mmaps: Vec<MmapArg<'a>>,
    scalars: Vec<ScalarArg>,
    inputs: Vec<StreamArg<'a>>,
    outputs: Vec<StreamArg<'a>>,
}

impl Arguments<'_> {
    /// Enable global and kernel-done interrupts, program every argument,
    /// then assert `ap_start`. AXI-Lite takes one little-endian word at a time.
    fn control_words(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let offsets = |span: &RangeInclusive<u32>| span.clone().step_by(4);
        let addresses = self.mmaps.iter().flat_map(move |arg| {
            let words = [arg.base_addr as u32, (arg.base_addr >> 32) as u32];
            offsets(&arg.registers).zip(words)
        });
        let scalars = self
            .scalars
            .iter()
            .flat_map(move |arg| offsets(&arg.registers).zip(scalar_words(&arg.bytes)));
        [(4, 1), (8, 1)]
            .into_iter()
            .chain(addresses)
            .chain(scalars)
            .chain([(0, 1)])
    }
}

fn classify_args<'a>(
    spec: &'a KernelSpec,
    scalar_values: &HashMap<u32, Vec<u8>>,
    dut: &Dut,
    base_addresses: &HashMap<String, u64>,
    backend: Backend,
) -> Result<Arguments<'a>> {
    use crate::metadata::{StreamDir, StreamProtocol};

    let controls: Vec<_> = spec.control_args().collect();
    let fifos = crate::metadata::zip_pkg::fifo_bindings(spec)?;
    let (pins, primaries) = dut.pins(&fifos, &spec.mode, &controls);
    let mut alias = dut.fifo_aliases(&pins, primaries);
    let mut args = Arguments::default();
    let hls = spec.mode == Mode::Hls;
    // A missing register would overwrite Vitis control state. Direct HLS
    // pins need no map. Size the address port as we validate each span.
    let lookup = register_lookup(&spec.scalar_register_map);
    let default_offset = hls.then_some(0);
    let mut required = |arg: &ArgSpec, control: &str| -> Result<_> {
        let offset = lookup(arg, control).or(default_offset).ok_or_else(|| {
            CosimError::Metadata(format!(
                "no control register offset for arg {:?}: the s_axi control register map is \
                 missing or incomplete (the map is read from packaged Verilog named \
                 *_control_s_axi.v or s_axi_control.v)",
                arg.name
            ))
        })?;
        let span = arg.register_span(offset)?;
        args.highest_register = args.highest_register.max(*span.end());
        Ok(span)
    };
    // Distinct host names can escape to the same local variable. State
    // always has a fixed prefix. A numeric suffix cannot be a bare name.
    let mut used = HashSet::new();
    let mut ident = |arg: &'a ArgSpec| {
        let name = backend.ident(&arg.name);
        if used.insert(name.clone()) {
            name
        } else {
            Cow::Owned(arg.id.to_string())
        }
    };

    for (arg, control) in &controls {
        match &arg.kind {
            ArgKind::Mmap {
                data_width,
                addr_width,
            } => {
                let registers = required(arg, control)?;
                let memory = pins.memory(&arg.name);
                let axi = arg.memory_port(memory);
                let (offset_port, data_width) = if hls {
                    let control = control.as_ref();
                    let offset = if arg.port.is_some() {
                        let pin = pins
                            .scalar(control)
                            .filter(|pin| dut.ports.contains_key(*pin))
                            .or_else(|| pins.renamed_input(memory));
                        backend.port(pin.unwrap_or(control))
                    } else if memory == arg.name
                        && !pins.is_scalar(control)
                        && dut.ports.contains_key(control)
                    {
                        backend.port(control)
                    } else {
                        backend.port(dut.direct_offset(&arg.name, &pins)?)
                    };
                    (offset, dut.axi_data_width(&axi)?.unwrap_or(*data_width))
                } else {
                    (String::new(), *data_width)
                };
                args.mmaps.push(MmapArg {
                    name: &arg.name,
                    ident: ident(arg),
                    offset_port,
                    axi,
                    data_width,
                    addr_width: *addr_width,
                    base_addr: base_addresses.get(&arg.name).copied().unwrap_or(0),
                    registers,
                });
            }
            ArgKind::Scalar { width } => {
                let registers = required(arg, control)?;
                args.scalars.push(ScalarArg {
                    port: backend.port(pins.scalar(&arg.name).unwrap_or(&arg.name)),
                    registers,
                    width: (*width).max(1),
                    bytes: normalized_scalar_bytes(
                        *width,
                        scalar_values.get(&arg.id).map(Vec::as_slice),
                    ),
                });
            }
            ArgKind::Stream {
                width,
                dir,
                protocol,
                ..
            } => {
                let writes = *dir == StreamDir::Out;
                let axis = *protocol == StreamProtocol::Axis;
                let fifo = hls && !axis;
                let [data, valid, ready] = stream_signals(&spec.mode, writes);
                let binding = fifos.get(&arg.name);
                let mut base = binding
                    .map(|names| names.primary.as_str())
                    .or(arg.port.as_deref())
                    .unwrap_or_else(|| pins.fifo(&arg.name));
                let mut primary = [base, data].concat();
                if fifo && binding.is_none() && !dut.ports.contains_key(primary.as_str()) {
                    if let Some(other) = alias(&arg.name, writes, false) {
                        base = other;
                        primary = [base, data].concat();
                    }
                }
                let peek = if writes || !hls {
                    None
                } else if let Some(names) = binding {
                    let base = names.peek.as_str();
                    let pin = [base, data].concat();
                    dut.ports
                        .contains_key(pin.as_str())
                        .then(|| (pin, [base, valid].concat()))
                } else {
                    // For a collapsed q[0], q_0_peek may belong to q_0.
                    // Try the physical q_s group's own peek first.
                    let collapsed = arg.name.strip_suffix("_0")
                        == Some(base.strip_suffix("_s").unwrap_or(base));
                    collapsed
                        .then_some(base)
                        .and_then(|name| alias(name, writes, true))
                        .or_else(|| alias(&arg.name, writes, true))
                        .map(|peek| ([peek, data].concat(), [peek, valid].concat()))
                };
                let width_bytes = (*width as usize).div_ceil(8);
                let payload_width_bits = if fifo {
                    dut.fifo_payload_bits(&spec.top_name, &primary, peek.as_ref(), width_bytes * 8)?
                } else {
                    width_bytes * 8
                };
                let pin = |suffix| backend.port([base, suffix].concat());
                let s = StreamArg {
                    name: &arg.name,
                    ident: ident(arg),
                    data: backend.port(primary),
                    valid: pin(valid),
                    ready: pin(ready),
                    last: pin("_TLAST"),
                    peek: peek.map(|(data, valid)| (backend.port(data), backend.port(valid))),
                    width_bytes,
                    payload_width_bits,
                    axis,
                };
                match dir {
                    StreamDir::In => args.inputs.push(s),
                    StreamDir::Out => args.outputs.push(s),
                }
            }
        }
    }
    Ok(args)
}

#[derive(Template)]
#[template(
    source = r#"{% let hls = spec.mode == Mode::Hls -%}
                {% if let Backend::Xsim = backend -%}
                    {% include "tb_xsim.sv.j2" %}
                {%- else -%}
                    {% include "tb_verilator.cpp.j2" %}
                {%- endif %}"#,
    ext = "txt",
    escape = "none"
)]
struct Testbench<'a> {
    spec: &'a KernelSpec,
    /// The host reads and writes registers during the run (rings).
    control: bool,
    required_control_width: u32,
    control_addr_width: u32,
    backend: Backend<'a>,
    args: &'a Arguments<'a>,
    buses: Vec<MmapBus<'a>>,
}

impl Testbench<'_> {
    fn control_channels(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        let reads = if self.control { &CONTROL_READ[..] } else { &[] };
        CONTROL_WRITE.into_iter().chain(reads.iter().copied())
    }
}

#[derive(Clone, Copy)]
enum Backend<'a> {
    Xsim,
    Verilator(&'a HashMap<String, &'a str>, Option<u32>),
}

impl Backend<'_> {
    fn render(
        self,
        spec: &KernelSpec,
        base_addresses: &HashMap<String, u64>,
        scalar_values: &HashMap<u32, Vec<u8>>,
    ) -> Result<String> {
        // Keep only resolved pin widths while rendering the testbench.
        let args;
        let testbench = {
            let top;
            let (dut, control_width) = match self {
                Self::Verilator(_, width) if spec.mode == Mode::Vitis => (Dut::default(), width),
                Self::Xsim | Self::Verilator(..) => {
                    top = Dut::read(spec);
                    let dut = Dut::parse(&top);
                    let width = dut.parameter("C_S_AXI_CONTROL_ADDR_WIDTH");
                    (dut, width)
                }
            };
            args = classify_args(spec, scalar_values, &dut, base_addresses, self)?;
            let required_control_width = args.highest_register.max(0x0c).bit_width();
            let width = control_width.unwrap_or_else(|| required_control_width.max(8));
            if width < required_control_width {
                let message = format!(
                    "packaged control address port is {width} bits, but register offsets require {required_control_width} bits"
                );
                match self {
                    Self::Xsim => return Err(CosimError::Metadata(message)),
                    Self::Verilator(..) if spec.mode == Mode::Vitis => {
                        eprintln!("frt-cosim: warning: {message}. Control writes will truncate.");
                    }
                    Self::Verilator(..) => {}
                }
            }
            Testbench {
                spec,
                control: !spec.rings.is_empty(),
                control_addr_width: width,
                required_control_width,
                backend: self,
                args: &args,
                buses: mmap_buses(&args.mmaps, matches!(self, Self::Xsim).then_some(&dut))?,
            }
        };
        testbench
            .render()
            .map_err(|e| CosimError::Metadata(format!("template render failed: {e}")))
    }
}

/// The data, valid and ready pins as seen by the testbench. A reader
/// consumes when `read` and `empty_n` coincide. A writer transfers on `write`
/// and `full_n`. The templates retain each protocol's handshake timing.
fn stream_signals(mode: &Mode, writes: bool) -> [&'static str; 3] {
    if *mode == Mode::Vitis {
        return ["_TDATA", "_TVALID", "_TREADY"];
    }
    let [data, status, transfer] = tapa_protocol::stream_ports(writes).map(|pin| pin.suffix);
    if writes {
        [data, transfer, status]
    } else {
        [data, status, transfer]
    }
}

/// One mmap argument as both testbench templates see it.
struct MmapArg<'a> {
    /// Raw argument name, as the host runtime knows it.
    name: &'a str,
    /// Backend identifier used to name this argument's generated state.
    ident: Cow<'a, str>,
    /// Backend spelling of the direct-offset scalar port (`<name>_offset`,
    /// or `<name>_r` on Vitis HLS 2025.1+ modules).
    offset_port: String,
    /// Unescaped M-AXI bus name. Escaped Verilog includes the pin suffix
    /// inside the escape, while C++ member names share a mangled prefix.
    axi: Cow<'a, str>,
    data_width: u32,
    addr_width: u32,
    base_addr: u64,
    registers: RangeInclusive<u32>,
}

impl MmapArg<'_> {
    fn data_width_bytes(&self) -> usize {
        (self.data_width as usize).div_ceil(8)
    }
}

/// The memory model advances by the transfer size and retires writes on
/// WLAST. Do not require burst-type pins or AWLEN on a custom master.
fn axi_signals() -> impl Iterator<Item = &'static tapa_protocol::AxiPort> {
    tapa_protocol::m_axi_compact_ports()
        .filter(|pin| !matches!(pin.suffix, "_AWLEN" | "_ARBURST" | "_AWBURST"))
}

/// One handshake and queue set per physical port. Arguments retain their
/// own registers and buffers in host order, independent of bus grouping.
struct MmapBus<'a> {
    port: &'a MmapArg<'a>,
    // Ascending by base. Both simulators fall back to the first region
    // below its base, then check the selected buffer's bounds.
    regions: Vec<&'a MmapArg<'a>>,
    // XSim declares a separate packed width for each ID and LOCK channel.
    read_id_width: usize,
    write_id_width: usize,
    read_lock_width: usize,
    write_lock_width: usize,
}

fn mmap_buses<'a>(args: &'a [MmapArg<'a>], xsim: Option<&Dut>) -> Result<Vec<MmapBus<'a>>> {
    let groups = memory_groups(args.iter().map(|arg| (arg.axi.as_ref().into(), arg)));
    let mut buses = Vec::with_capacity(groups.len());
    for mut regions in groups {
        let port = regions[0];
        regions.sort_unstable_by_key(|arg| arg.base_addr);
        for [a, b] in regions.array_windows() {
            if a.data_width != b.data_width
                || a.addr_width != b.addr_width
                || a.base_addr == b.base_addr
            {
                return Err(CosimError::Metadata(format!(
                    "arguments {:?} and {:?} on {:?} need the same bus widths and distinct base addresses",
                    a.name, b.name, port.axi
                )));
            }
        }
        // Prefer each ID's response over the opposite channel for a symbolic range.
        let pin = |suffix: &str| xsim?.width(&[port.axi.as_ref(), suffix].concat());
        let read = pin("_ARID").or_else(|| pin("_RID"));
        let write = pin("_AWID").or_else(|| pin("_BID"));
        let read_lock_width = pin("_ARLOCK").unwrap_or(1);
        buses.push(MmapBus {
            port,
            regions,
            read_id_width: read.or(write).unwrap_or(1),
            write_id_width: write.or(read).unwrap_or(1),
            read_lock_width,
            write_lock_width: pin("_AWLOCK").unwrap_or(read_lock_width),
        });
    }
    Ok(buses)
}

/// One scalar argument as both testbench templates see it.
struct ScalarArg {
    /// Backend spelling of the DUT port carrying this scalar.
    port: String,
    registers: RangeInclusive<u32>,
    width: u32,
    bytes: Vec<u8>,
}

/// One stream argument as both testbench templates see it.
struct StreamArg<'a> {
    /// Raw argument name, as the host runtime knows it.
    name: &'a str,
    /// Backend identifier used to name this argument's generated state.
    ident: Cow<'a, str>,
    data: String,
    valid: String,
    ready: String,
    last: String,
    /// The matching data and valid pins of an HLS peek port.
    peek: Option<(String, String)>,
    /// Payload storage bytes in the host frame, before its EoT/TLAST byte.
    width_bytes: usize,
    /// Exact RTL payload bits, excluding the `ApFifo` `EoT` bit.
    payload_width_bits: usize,
    /// True when the stream uses AXI-Stream (Vitis mode).
    axis: bool,
}

#[cfg(test)]
#[path = "../../../../tapa-core/tapa-ir/tests/common/direct_offsets.rs"]
mod direct_offsets;

#[cfg(test)]
mod tests {
    use super::{classify_args, Dut, KernelSpec, Mode};
    use crate::metadata::{ArgKind, ArgSpec};
    use std::collections::HashMap;

    fn scalar_spec(mode: Mode) -> KernelSpec {
        let scalar = ArgSpec::new(0, "n".into(), ArgKind::Scalar { width: 32 });
        KernelSpec::new("Top".into(), mode, vec![scalar])
    }

    fn classify<'a>(spec: &'a KernelSpec, dut: &Dut) -> crate::error::Result<super::Arguments<'a>> {
        classify_args(
            spec,
            &HashMap::new(),
            dut,
            &HashMap::new(),
            super::Backend::Xsim,
        )
    }

    fn scalar_offset(spec: &KernelSpec) -> crate::error::Result<u32> {
        let args = classify(spec, &Dut::default())?;
        assert_eq!(args.scalars.len(), 1);
        Ok(*args.scalars[0].registers.start())
    }

    /// A Vitis-mode arg missing from the control register map must be
    /// an error: falling back to offset 0 writes every such scalar over
    /// the control registers and silently corrupts the cosimulation.
    #[test]
    fn missing_register_offset_is_an_error_in_vitis_mode() {
        let spec = scalar_spec(Mode::Vitis);
        let error = scalar_offset(&spec).expect_err("offset 0 fallback must not happen");
        assert!(
            error.to_string().contains("control register offset"),
            "unexpected error: {error}"
        );
    }

    /// HLS-mode testbenches drive ports directly and never consult the
    /// register file, so an empty map stays fine there.
    #[test]
    fn missing_register_offset_is_fine_in_hls_mode() {
        let spec = scalar_spec(Mode::Hls);
        assert_eq!(scalar_offset(&spec).expect("classify"), 0);
    }

    #[test]
    fn register_aliases_must_agree_unless_the_exact_pin_matches() {
        let mut spec = scalar_spec(Mode::Vitis);
        let mut bind = |pin: &str, offset| {
            spec.scalar_register_map.insert(pin.to_owned(), offset);
            scalar_offset(&spec).ok()
        };
        assert_eq!(bind("N_Offset", 0x1c), Some(0x1c));
        assert_eq!(bind("N_OFFSET", 0x1c), Some(0x1c));
        assert_eq!(bind("N_OFFSET", 0x10), None);
        assert_eq!(bind("n_offset", 0x1c), Some(0x1c));
        assert_eq!(bind("N", 0x20), Some(0x20));
        assert_eq!(bind("n", 0x30), Some(0x30));
    }

    #[test]
    fn xml_buses_bind_dut_pins_without_renaming_host_arguments() {
        let mut spec = crate::metadata::xo::parse_kernel_xml(
            r#"<kernel name="Top">
            <port name="rx" mode="read_only"/>
            <port name="left" mode="read_only"/>
            <port name="right" mode="read_only"/>
            <arg id="0" name="data" addressQualifier="1" port="M_AXI_GMEM"/>
            <arg id="1" name="a.b" addressQualifier="4" port="rx"/>
            <arg id="2" name="sink" addressQualifier="4" port="different_label"/>
            <arg id="3" name="a_b" addressQualifier="4" port="left"/>
            <arg id="4" name="a__02eb" addressQualifier="4" port="right"/>
        </kernel>"#,
        )
        .expect("kernel.xml");
        let rtl = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            rtl.path(),
            "module Top(output m_axi_gmem_ARADDR, input rx_TDATA, RX_TDATA,
                        left_TDATA, right_TDATA, output sink_TDATA); endmodule",
        )
        .unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        super::resolve_interfaces(&mut spec).unwrap();
        spec.scalar_register_map.insert("data".into(), 0x10);
        let pins = HashMap::new();
        for backend in [super::Backend::Xsim, super::Backend::Verilator(&pins, None)] {
            let args = classify_args(
                &spec,
                &HashMap::new(),
                &Dut::default(),
                &HashMap::new(),
                backend,
            )
            .expect("arguments");
            assert_eq!(args.mmaps[0].name, "data");
            assert_eq!(args.mmaps[0].axi, "m_axi_gmem");
            assert_eq!(args.inputs[0].name, "a.b");
            assert_eq!(args.inputs[0].data, "rx_TDATA");
            assert_eq!(args.outputs[0].data, "sink_TDATA");
            // Both conventional escapes of a.b are themselves queue names.
            assert_ne!(args.inputs[0].ident, args.inputs[1].ident);
            assert_ne!(args.inputs[0].ident, args.inputs[2].ident);
        }
    }

    #[test]
    fn numbered_fifo_keeps_its_host_name_and_excludes_other_scalar_pins() {
        use crate::metadata::{StreamDir, StreamProtocol};
        let mut spec = scalar_spec(Mode::Hls);
        spec.args[0].name = "din_s".to_owned();
        spec.args.push(ArgSpec::new(
            1,
            "din_peek_dout".into(),
            ArgKind::Scalar { width: 32 },
        ));
        spec.args.push(ArgSpec::new(
            2,
            "din_s".into(),
            ArgKind::Stream {
                width: 32,
                depth: 16,
                dir: StreamDir::In,
                protocol: StreamProtocol::ApFifo,
            },
        ));
        let ports = "input [31:0] din_s_r, din_peek_dout_r;
            input [1:33] din_s7_dout;
            input [39:7] din_peek_dout;
            input din_s7_empty_n, din_peek_empty_n;
            output din_s7_read, din_peek_read;";
        let args = classify(&spec, &Dut::parse(ports)).unwrap();
        assert_eq!(args.scalars[0].port, "din_s_r");
        assert_eq!(args.scalars[1].port, "din_peek_dout_r");
        assert_eq!(args.inputs[0].name, "din_s");
        assert_eq!(args.inputs[0].data, "din_s7_dout");
        assert_eq!(args.inputs[0].payload_width_bits, 32);
        assert_eq!(
            args.inputs[0].peek.as_ref().expect("peek pins").0,
            "din_peek_dout"
        );
        let partial = ports.replace(", din_peek_read", "");
        let args = classify(&spec, &Dut::parse(&partial)).unwrap();
        assert_eq!(args.scalars[1].port, "din_peek_dout");
        assert!(args.inputs[0].peek.is_none(), "a scalar is not a peek port");
        let ambiguous =
            format!("{ports} input [32:0] din_s9_dout; input din_s9_empty_n; output din_s9_read;");
        let Err(error) = classify(&spec, &Dut::parse(&ambiguous)) else {
            panic!("two complete FIFO aliases cannot select a unique stream");
        };
        assert!(error.to_string().contains("din_s_dout"), "{error}");
    }

    /// HLS 2025.2 transfers a three-word record on a four-word bus.
    /// Generated upper tasks declare the width directly and leaves use
    /// an HLS parameter. A nonliteral default gives no usable width.
    #[test]
    fn hls_mmap_lanes_follow_the_master_width() {
        let memory = ArgKind::Mmap {
            data_width: 96,
            addr_width: 64,
        };
        let mut spec = KernelSpec::new(
            "Top".into(),
            Mode::Hls,
            vec![ArgSpec::new(0, "src".into(), memory)],
        );
        spec.scalar_register_map.insert("src".into(), 0x10);
        for (mode, range, bytes) in [
            (Mode::Hls, "127:0", 16),
            (Mode::Hls, "128 - 1:0", 16),
            (Mode::Hls, "(1_28 - 1):0", 16),
            (Mode::Hls, "(BUS)-1:0", 16),
            (Mode::Hls, "C_M_AXI_SRC_DATA_WIDTH - 1:0", 16),
            (Mode::Hls, "DATA_BITS-1:0", 16),
            (Mode::Hls, r"BASE:\127 ", 16),
            (Mode::Hls, "0:1][63:0", 16),
            (Mode::Vitis, "127:0", 12),
            (Mode::Vitis, "CUSTOM_WIDTH - 1:0", 12),
        ] {
            spec.mode = mode;
            let code = format!(
                r"parameter C_M_AXI_SRC_DATA_WIDTH = 128;
                 parameter CUSTOM_WIDTH = 64 + 64;
                 if (1) localparam BUS = 32;
                 parameter BUS = (1_28);
                 input [63:0] src_r;
                 input [{range}] m_axi_src_RDATA;
                 output [{range}] m_axi_src_WDATA;
                 parameter DATA_BITS = 128, BASE = 4, \127 = 131;
                 generate if (1) begin : inner
                     localparam CUSTOM_WIDTH = 256;
                 end endgenerate"
            );
            let args = classify(&spec, &Dut::parse(&code)).unwrap();
            assert_eq!(args.mmaps[0].data_width_bytes(), bytes);
        }

        spec.mode = Mode::Hls;
        let lanes = |pins: &str| {
            let code = format!("input [63:0] src_r; {pins}");
            classify(&spec, &Dut::parse(&code)).map(|args| args.mmaps[0].data_width_bytes())
        };
        assert_eq!(lanes("").unwrap(), 12);
        assert_eq!(
            lanes(r"input signed [127:0] other, \m_axi_src_RDATA ;").unwrap(),
            16
        );
        assert_eq!(lanes("output [1:0][63:0] m_axi_src_WDATA;").unwrap(), 16);
        for (pins, needle) in [
            (
                "parameter BUS=64+64; input [BUS-1:0] m_axi_src_RDATA; output [127:0] m_axi_src_WDATA;",
                "m_axi_src_RDATA",
            ),
            (
                "parameter signed [7:0] BUS=128; output [BUS-1:0] m_axi_src_WDATA;",
                "m_axi_src_WDATA",
            ),
            ("input [6:0] m_axi_src_RDATA;", "m_axi_src_RDATA"),
            ("input word_t [7:0] m_axi_src_RDATA;", "m_axi_src_RDATA"),
            ("input [127:0] m_axi_src_RDATA [0:N[1]];", "m_axi_src_RDATA"),
            (
                "input [127:0] m_axi_src_RDATA;\n`ifndef B\noutput [95:0] m_axi_src_WDATA;\n`endif",
                "m_axi_src_WDATA",
            ),
            (
                "input [4294967295:0][4294967295:0] m_axi_src_RDATA;",
                "m_axi_src_RDATA",
            ),
            (
                "input [127:0] m_axi_src_RDATA; output reg [95:0] x={32'b0,64'b0}, m_axi_src_WDATA;",
                "conflicting HLS AXI data widths",
            ),
        ] {
            let error = lanes(pins).unwrap_err().to_string();
            assert!(error.contains(needle), "{pins}: {error}");
        }
    }

    /// Either order is legal for overlapping aliases. An unused `Q_r`
    /// must not displace the exact `Q` pin of a handwritten module.
    #[test]
    fn hls_control_aliases_follow_physical_declaration_order() {
        let args = (0..)
            .zip(["ap_done", "AP_DONE", "ap_done_r", "q", "Q"])
            .map(|(id, name)| ArgSpec::new(id, name.into(), ArgKind::Scalar { width: 32 }))
            .collect();
        let spec = KernelSpec::new("Top".into(), Mode::Hls, args);
        for (first, last) in [("ap_done_r", "ap_done_r_r"), ("ap_done_r_r", "ap_done_r")] {
            let code =
                format!("output ap_done; input [31:0] {first}, AP_DONE_r1, {last}, q, Q, Q_r;");
            let args = classify(&spec, &Dut::parse(&code)).unwrap();
            assert_eq!(args.scalars[0].port, first);
            assert_eq!(args.scalars[2].port, last);
            assert_eq!(args.scalars[4].port, "Q");
        }
    }

    /// HLS 2025.2 numbers the pointer after the reserved scalar spellings.
    #[test]
    fn hls_scalar_aliases_do_not_drive_a_direct_offset() {
        let mut spec = scalar_spec(Mode::Hls);
        spec.args[0] = ArgSpec::new(
            0,
            "data".into(),
            ArgKind::Mmap {
                data_width: 32,
                addr_width: 64,
            },
        );
        for (id, name) in (1..).zip(["data_offset", "data_r", "data_r1", "data_r2"]) {
            spec.args
                .push(ArgSpec::new(id, name.into(), ArgKind::Scalar { width: 32 }));
        }
        let ports = "input [31:0] data_offset, data_r_r, data_r1, data_r2;";
        let code = format!("{ports} input [63:0] data_r3;");
        let args = classify(&spec, &Dut::parse(&code)).unwrap();
        assert_eq!(args.mmaps[0].offset_port, "data_r3");
        let signals = args
            .scalars
            .into_iter()
            .map(|arg| arg.port)
            .collect::<Vec<_>>();
        assert_eq!(signals, ["data_offset", "data_r_r", "data_r1", "data_r2"]);
        for pins in [
            ports.to_owned(),
            ports.replace("data_offset", "data_offset_r"),
        ] {
            let Err(err) = classify(&spec, &Dut::parse(&pins)) else {
                panic!("a scalar and mmap cannot drive the same pin");
            };
            assert!(err.to_string().contains("belongs to a scalar"), "{err}");
        }
        spec.args.push(ArgSpec::new(
            5,
            "data_offset_tapa".into(),
            ArgKind::Scalar { width: 32 },
        ));
        let code =
            format!("{ports} input [31:0] data_offset_tapa; input [63:0] data_offset_tapa_tapa;");
        let args = classify(&spec, &Dut::parse(&code)).unwrap();
        assert_eq!(args.mmaps[0].offset_port, "data_offset_tapa_tapa");
        assert_eq!(args.scalars[4].port, "data_offset_tapa");

        // If HLS also renames the master, its predicted address can
        // become the physical pin of the scalar data_r.
        spec.args[1].name = "data_r_offset".into();
        let dut = Dut::parse(
            "output [63:0] m_axi_data_r_ARADDR;
             input [31:0] data_r_offset, data_r_r, data_r1, data_r2, data_offset_tapa;",
        );
        assert!(classify(&spec, &dut).is_err());

        // One address and three scalars share a stem. The older address
        // spelling must leave the same three scalar inputs in order.
        let names = ["edge_r", "EDGE", "edge", "edge_r_r"];
        spec.args.truncate(names.len());
        for (arg, name) in spec.args.iter_mut().zip(names) {
            arg.name = name.into();
        }
        for address in ["edge_r_r47", "edge_r_offset"] {
            let code = format!(
                "output [63:0] m_axi_edge_r_ARADDR;
                 input [63:0] {address};
                 input [31:0] EDGE_r_r_r, edge_r_r_r_r, edge_r_r_r_r_r;"
            );
            let args = classify(&spec, &Dut::parse(&code)).unwrap();
            assert_eq!(args.mmaps[0].offset_port, address);
            assert_eq!(args.scalars[0].port, "EDGE_r_r_r");
            assert_eq!(args.scalars[1].port, "edge_r_r_r_r");
            assert_eq!(args.scalars[2].port, "edge_r_r_r_r_r");
        }
    }

    #[test]
    fn port_declaration_scopes_widths_to_the_declarator() {
        let verilog = vec![concat!(
            "// output [7:0] m_axi_mem_ARID;\n",
            "/* input [15:0] comment_only; */\n",
            "(* note=\"input [20:0] s_axis_a_TDATA; http://x/*y*/\" *) module \\Top (\n",
            "    input [6:0] \\a//b , output [5:0] \\x/*y*/ ,\n",
            "    input [4:0] \\endmodule , \\a\"b\" , output [2:0] m_axi_mem_ARID,\n",
            "    /* output [4:0] m_axi_mem_ARLOCK; */\n",
            "    output m_axi_mem_ARLOCK,\n",
            "    input [7:0] s_axis_a_TDATA, s_axis_a_TVALID\n",
            "); endmodule"
        )
        .to_owned()];
        let top = Dut::find(verilog, "Top");
        let dut = Dut::parse(&top);
        assert_eq!(dut.width("a//b"), Some(7));
        assert_eq!(dut.width("x/*y*/"), Some(6));
        assert_eq!(dut.width("endmodule"), Some(5));
        assert_eq!(dut.width("a\"b\""), Some(5));
        assert_eq!(dut.width("m_axi_mem_ARID"), Some(3));
        // The scalar declarator must not inherit the sibling's [2:0].
        assert_eq!(dut.width("m_axi_mem_ARLOCK"), Some(1));
        // A shared dimension covers every name in its own segment.
        assert_eq!(dut.width("s_axis_a_TDATA"), Some(8));
        assert_eq!(dut.width("s_axis_a_TVALID"), Some(8));
        assert_eq!(dut.width("no_such_port"), None);
        assert_eq!(
            dut.width("comment_only"),
            None,
            "commented declarations must not create ports"
        );
        // A name that is only a prefix of another port is not a match.
        assert_eq!(dut.width("m_axi_mem_ARI"), None);

        // A symbolic storage range leaves the decimal defaults usable for
        // stream, ID and control pins. A local shadow cannot supply them.
        let dut = Dut::parse(
            "if (1) begin : hidden localparam PAYLOAD=17, ID=3, CTRL=5; end
            parameter W=8; parameter [W-1:0] PAYLOAD=33, ID=7, CTRL=9;
            input [PAYLOAD-1:0] q_dout; output [ID-1:0] m_axi_mem_ARID;",
        );
        assert_eq!(dut.width("q_dout"), Some(33));
        assert_eq!(dut.width("m_axi_mem_ARID"), Some(7));
        assert_eq!(dut.parameter("CTRL"), Some(9));
    }

    #[test]
    fn direct_offset_probe_order_follows_naming_fixture() {
        super::direct_offsets::check(|base, rtl| {
            Dut::parse(&Dut::find(rtl.map(str::to_owned), "m"))
                .direct_offset(base, &tapa_protocol::HlsPins::default())
                .unwrap()
        });
    }
}
