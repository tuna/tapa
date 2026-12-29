pub(crate) mod names;
pub mod verilator;
pub mod xsim;

use askama::Template;
use indexmap::IndexMap;
use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use tapa_protocol::verilog::{declaration_words, modules};
use tapa_protocol::{axis_ports, AxiPort, AxiWidth, HlsPins, PortDir};

use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::{
    normalized_scalar_bytes, scalar_words, ArgKind, ArgSpec, KernelSpec, Mode, Register, StreamDir,
};

/// AXI-Lite channels as (testbench output, DUT acceptance).
/// Each offered transfer is held independently until its own rising edge.
const CONTROL_WRITE: [(&str, &str); 3] = [
    ("AWVALID", "AWREADY"),
    ("WVALID", "WREADY"),
    ("BREADY", "BVALID"),
];
const CONTROL_READ: [(&str, &str); 2] = [("ARVALID", "ARREADY"), ("RREADY", "RVALID")];

/// Fold only on an exact miss. A differing value makes that spelling
/// ambiguous. Keep a missing spelling distinct for XML port fallback.
fn folded<'a, V: Copy + Eq>(
    pairs: impl Iterator<Item = (&'a str, V)>,
) -> impl Fn(&str) -> Option<Option<V>> {
    let index = LazyCell::new(|| {
        let mut aliases = HashMap::with_capacity(pairs.size_hint().0);
        for (key, value) in pairs {
            let slot = aliases
                .entry(key.to_ascii_lowercase())
                .or_insert(Some(value));
            if *slot != Some(value) {
                *slot = None;
            }
        }
        aliases
    });
    move |key| index.get(&key.to_ascii_lowercase()).copied()
}

fn register_lookup(map: &BTreeMap<String, u32>) -> impl Fn(&ArgSpec, &str) -> Option<u32> + '_ {
    let alias = folded(map.iter().map(|(k, &v)| (k.as_str(), v)));
    let get = move |name: &str| map.get(name).copied().or_else(|| alias(name).flatten());
    move |arg, key| {
        get(key).or_else(|| match arg.kind {
            ArgKind::Mmap { .. } => get(&arg.name),
            ArgKind::Scalar { .. } => get(&format!("{}_offset", arg.name)),
            ArgKind::Stream { .. } => None,
        })
    }
}

/// A selected declaration. Leave conditional pins to elaboration.
#[derive(Clone, Copy)]
struct Pin<'a> {
    name: &'a str,
    bits: Option<usize>,
    direction: Option<PortDir>,
}

impl Pin<'_> {
    fn check(&self, name: &str, dir: PortDir, width: AxiWidth, last: u64) -> Result<()> {
        let Some(bits) = self.bits else { return Ok(()) };
        let problem = match (self.direction, width) {
            (Some(actual), _) if actual != dir => {
                format!("has the wrong direction (expected {dir:?})")
            }
            (_, AxiWidth::Fixed(n)) if bits != n as usize => {
                format!("has {bits} bits, expected {n}")
            }
            (_, AxiWidth::Address) if bits < (last.bit_width() as usize) => {
                format!("has {bits} bits, cannot reach address {last:#x}")
            }
            _ => return Ok(()),
        };
        Err(CosimError::Metadata(format!("pin '{name}' {problem}")))
    }
}

/// Inspect only the DUT, once, for both simulation backends. HLS writes
/// both ANSI headers and old-style direction declarations after the header.
#[derive(Default)]
struct Dut<'src> {
    ports: IndexMap<&'src str, (tapa_protocol::verilog::PinWidth<'src>, Option<PortDir>)>,
    parameters: HashMap<&'src str, u32>,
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
        self.parameters.get(name).copied()
    }

    fn width(&self, name: &str) -> Option<usize> {
        self.pin(name.trim_start_matches('\\').trim_end())?.bits
    }

    fn pin(&self, name: &str) -> Option<Pin<'src>> {
        let (&name, &(pin, direction)) = self.ports.get_key_value(name)?;
        let bits = pin.bits(|key| self.parameter(key));
        Some(Pin {
            name,
            bits,
            direction,
        })
    }

    /// XML owns the host frame. An RTL pin can carry the exact payload
    /// or pad it to a whole byte. Opaque declarations leave XML in charge.
    fn check_axis(&self, base: &str, width: u32, writes: bool, name: &mut String) -> Result<()> {
        let capacity = data_bytes(base, width)? * 8;
        base.clone_into(name);
        for pin in axis_ports(writes) {
            name.truncate(base.len());
            name.push_str(pin.suffix);
            // A conditional declaration can also change direction.
            let Some(declared) = self.pin(name) else {
                continue;
            };
            let Some(bits) = declared.bits else {
                continue;
            };
            if declared.direction.is_some_and(|dir| dir != pin.direction) {
                return Err(CosimError::Metadata(format!(
                    "AXIS pin '{name}' has the wrong direction (expected {:?})",
                    pin.direction
                )));
            }
            let min = pin.width(width) as usize;
            let max = if pin.is_data { capacity } else { 1 };
            if !(min..=max).contains(&bits) {
                return Err(CosimError::Metadata(format!(
                    "AXIS pin '{name}' has {bits} bits, incompatible with the expected {min}-bit signal"
                )));
            }
        }
        Ok(())
    }

    /// A primary needs all three pins. A peek needs only data and
    /// availability. Never take a pin from a different group.
    fn fifo_groups<'a>(
        &'a self,
        pins: &'a HlsPins<'a>,
        fifos: &'a tapa_ir::port::HlsFifos,
        reserved: &'a HashSet<(&str, bool)>,
    ) -> impl Fn(&ArgSpec, bool, Option<&str>) -> Option<[&'src str; 3]> + Copy + 'a {
        move |arg, writes, primary| {
            let peek = primary.is_some();
            let [data, status, transfer] = tapa_protocol::stream_ports(writes);
            let binding = fifos.get(&arg.name);
            let group = |base: &str| {
                let find = |pin: &tapa_protocol::StreamPort| {
                    let name = if binding.is_some() {
                        [base, pin.suffix].concat()
                    } else {
                        pins.fifo_candidate(base, pin.suffix, peek)?
                    };
                    let (&name, (_, direction)) = self.ports.get_key_value(name.as_str())?;
                    (*direction == Some(pin.direction)).then_some(name)
                };
                Some([
                    find(data)?,
                    find(status)?,
                    if peek { "" } else { find(transfer)? },
                ])
            };
            if let Some(names) = binding {
                if names.writes != writes {
                    return None;
                }
                return group(names.pin_group(peek)?);
            }
            if !peek {
                let base = arg.port.as_deref().unwrap_or(&arg.name);
                // A partial primary cannot silently redirect a host queue.
                let exact = [pins.fifo(base), data.suffix].concat();
                if self.ports.contains_key(exact.as_str()) {
                    return group(base);
                }
            }
            // For a collapsed q[0], q_0_peek can belong to q_0.
            let collapsed = primary.filter(|base| {
                arg.name.strip_suffix("_0") == Some(base.strip_suffix("_s").unwrap_or(base))
            });
            let mut matches = collapsed
                .into_iter()
                .chain([arg.name.as_str()])
                .flat_map(|name| names::fifo_names(name, peek))
                .filter_map(|stem| group(&stem))
                .filter(|[pin, ..]| {
                    !reserved.contains(&(pin.strip_suffix(data.suffix).unwrap(), writes))
                });
            let first = matches.next()?;
            (peek || matches.all(|other| other == first)).then_some(first)
        }
    }

    /// HLS adds an `EoT` bit to the exact payload. The host frame can have
    /// padding, so it cannot substitute for a scalar or symbolic RTL range.
    fn fifo_payload_bits(&self, top: &str, data: &str, capacity: usize) -> Result<usize> {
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
        Ok(bits)
    }

    fn pins<'a>(
        &'a self,
        fifos: &tapa_ir::port::HlsFifos,
        controls: &'a [(&ArgSpec, Cow<'_, str>)],
    ) -> (HlsPins<'a>, HashSet<(&'a str, bool)>) {
        if controls.is_empty() {
            return Default::default();
        }
        let streams: HashMap<_, _> = controls
            .iter()
            .enumerate()
            .filter_map(|(order, (arg, _))| {
                let ArgKind::Stream { dir, .. } = &arg.kind else {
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
fn bind_registers(spec: &mut KernelSpec, top: &str) -> Result<()> {
    let candidates = spec.verilog_files.iter().filter_map(|path| {
        let file = path.file_name()?.to_str()?;
        (file.ends_with("_control_s_axi.v") || file.ends_with("s_axi_control.v"))
            .then_some((path, file))
    });
    let competing = match candidates.clone().take(2).count() {
        0 => return Ok(()),
        1 => false,
        _ => true,
    };
    let instances = LazyCell::new(|| {
        // A port list, instance range or parameter override identifies Type.
        let mut names = HashSet::new();
        let mut pair = ["", ""];
        for word in declaration_words(top) {
            let [module, instance] = pair;
            if matches!(word, "(" | "[")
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
    let is_control = |arg: &ArgSpec| !matches!(arg.kind, ArgKind::Stream { .. });
    let logical: Vec<_> = spec
        .control_args()
        .filter(|(arg, _)| is_control(arg))
        .map(|(_, pin)| pin.into_owned())
        .collect();
    let mut maps = Vec::new();
    for (path, file) in candidates {
        let text = std::fs::read_to_string(path)?;
        let mut declared = modules(&text).peekable();
        let first = declared.next();
        let shared = declared.peek().is_some();
        let mut selected = first
            .into_iter()
            .chain(declared)
            .filter(|(name, _)| (shared || competing) && instances.contains(name));
        let active = selected.next();
        // Preserve the preamble of a single module. In shared files each
        // instantiated module has its own namespace and HLS register table.
        for (name, body) in std::iter::once(active.unwrap_or(("", &text))).chain(selected) {
            let (source, scope) = if shared && active.is_some() {
                (Cow::Owned(format!("{file} ({name})")), body)
            } else {
                (Cow::Borrowed(file), text.as_str())
            };
            let bindings = tapa_protocol::control_register_bindings(scope, &logical)
                .map_err(|message| format!("{file:?}: {message}"));
            // A helper with no table must not hide a real or unresolved map.
            let rank = match active {
                Some(_) => (true, !bindings.as_ref().is_ok_and(BTreeMap::is_empty)),
                None => (false, file == expected),
            };
            maps.push((rank, source, bindings));
        }
    }
    maps.sort_unstable_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let (rank, file, registers) = maps.pop().expect("at least one control candidate");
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

    // A simulation using the slave's address can succeed even when XRT
    // would program a different register from kernel.xml.
    let registers = registers.map_err(CosimError::Metadata)?;
    if registers.is_empty() {
        return Ok(());
    }
    let lookup = register_lookup(&registers);
    let args = spec.args.iter_mut().filter(|arg| is_control(arg));
    for (arg, control) in args.zip(logical) {
        let Some(decoded) = lookup(arg, &control) else {
            continue;
        };
        if let Register::Declared(declared) = arg.register {
            if declared != decoded {
                return Err(CosimError::Metadata(format!(
                    "kernel.xml places arg {:?} at register offset {declared:#x}, but the control \
                     slave decodes it at {decoded:#x}: on hardware XRT would write it to the wrong \
                 register",
                    arg.name
                )));
            }
        }
        arg.register = Register::Decoded(decoded);
    }
    Ok(())
}

/// Vitis HLS can describe `M_AXI_GMEM` in XML and emit `m_axi_gmem` in
/// Verilog. Resolve explicit XML ports before both placement and rendering.
/// Exact spellings win. Only a unique match can establish different case.
pub(crate) fn resolve_interfaces(spec: &mut KernelSpec) -> Result<()> {
    let top = Dut::read(spec);
    bind_registers(spec, &top)?;
    let dut = Dut::parse(&top);
    let alias = folded(dut.ports.keys().filter_map(|&pin| {
        let (base, suffix) = pin.rsplit_once('_')?;
        matches!(suffix, "ARADDR" | "TDATA").then_some((pin, base))
    }));
    // Host queues use argument names. DUT pins use resolved port names.
    let mut pin = String::new();
    let mut claimed = HashSet::new();
    for arg in &mut spec.args {
        let (prefix, suffix) = match arg.kind {
            ArgKind::Mmap { .. } => (tapa_protocol::M_AXI_PREFIX, "_ARADDR"),
            ArgKind::Stream { .. } => ("", "_TDATA"),
            ArgKind::Scalar { .. } => continue,
        };
        if let Some(port) = &mut arg.port {
            pin.clone_from(port);
            pin.push_str(suffix);
            if !dut.ports.contains_key(pin.as_str()) {
                match alias(&pin) {
                    Some(Some(base)) => base.clone_into(port),
                    None if dut
                        .ports
                        .contains_key(format!("{prefix}{}{suffix}", arg.name).as_str()) =>
                    {
                        arg.port = None;
                    }
                    _ => {}
                }
            }
        }
        if let ArgKind::Stream { width, dir, .. } = &arg.kind {
            let base = arg.port.as_deref().unwrap_or(&arg.name);
            for (kind, key) in [("host stream", arg.name.as_str()), ("AXIS port", base)] {
                if !claimed.insert((kind, key)) {
                    return Err(CosimError::Metadata(format!(
                        "{kind} '{key}' is bound more than once"
                    )));
                }
            }
            dut.check_axis(base, *width, *dir == StreamDir::Out, &mut pin)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Arguments<'a> {
    required_control_width: u32,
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

/// Both drivers need at least one byte. `XSim` indexes the last bit and
/// Verilator uses the bus byte count as a divisor for lane selection.
fn data_bytes(name: &str, bits: u32) -> Result<usize> {
    NonZeroU32::new(bits)
        .map(|width| width.get().div_ceil(8) as usize)
        .ok_or_else(|| CosimError::Metadata(format!("zero data width for argument {name:?}")))
}

fn classify_args<'a>(
    spec: &'a KernelSpec,
    ctx: &CosimContext,
    dut: &Dut,
    backend: Backend,
) -> Result<Arguments<'a>> {
    let hls = spec.mode == Mode::Hls;
    let controls: Vec<_> = if hls {
        spec.control_args().collect()
    } else {
        Vec::new()
    };
    let fifos = crate::metadata::zip_pkg::fifo_bindings(spec)?;
    let (pins, mut primaries) = dut.pins(&fifos, &controls);
    let primary = dut.fifo_groups(&pins, &fifos, &primaries);
    let mut inputs = Vec::new();
    let mut claimed = HashSet::new();
    let mut claim = |[pin, status, transfer]: [_; 3]| {
        // Check the selected group, so a malformed primary cannot redirect
        // the queue to a different alias. Peeks have no transfer pin.
        for (name, dir) in [(status, PortDir::Input), (transfer, PortDir::Output)] {
            if let Some(pin) = backend.pin(dut, name) {
                pin.check(name, dir, AxiWidth::Fixed(1), 0)?;
            }
        }
        claimed.insert(pin).then_some(()).ok_or_else(|| {
            CosimError::Metadata(format!("HLS FIFO pin '{pin}' is bound more than once"))
        })
    };
    let mut args = Arguments::default();
    // A missing register would overwrite Vitis control state. Direct HLS
    // pins need no map. Size the address port as we validate each span.
    let default_offset = hls.then_some(0);
    let mut registers = Vec::new();
    let mut required = |arg: &'a ArgSpec| -> Result<_> {
        let offset = arg.decoded_offset().or(default_offset).ok_or_else(|| {
            CosimError::Metadata(format!(
                "no control register offset for arg {:?}: the s_axi control register map is \
                 missing or incomplete (the map is read from packaged Verilog named \
                 *_control_s_axi.v or s_axi_control.v)",
                arg.name
            ))
        })?;
        let span = arg.register_span(offset)?;
        if !hls {
            registers.push((
                arg.name.as_str(),
                u64::from(offset),
                u64::from(*span.end() - offset) + 4,
            ));
        }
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

    for (i, arg) in spec.args.iter().enumerate() {
        match &arg.kind {
            ArgKind::Mmap {
                data_width,
                addr_width,
            } => {
                let registers = required(arg)?;
                let memory = pins.memory(&arg.name);
                let axi = arg.memory_port(memory);
                let buffer = ctx.buffers.get(&arg.name);
                let base_addr = buffer.map_or(0, |b| b.base_addr);
                let last = buffer.map_or(0, |b| {
                    base_addr.saturating_add(b.segment.byte_len().saturating_sub(1) as u64)
                });
                let offset_port = if hls {
                    let control = controls[i].1.as_ref();
                    let offset = if arg.port.is_some() {
                        let pin = pins
                            .scalar(control)
                            .filter(|pin| dut.ports.contains_key(*pin))
                            .or_else(|| pins.renamed_input(memory));
                        Cow::Borrowed(pin.unwrap_or(control))
                    } else if memory == arg.name
                        && !pins.is_scalar(control)
                        && dut.ports.contains_key(control)
                    {
                        Cow::Borrowed(control)
                    } else {
                        Cow::Owned(dut.direct_offset(&arg.name, &pins)?)
                    };
                    if let Some(pin) = backend.pin(dut, &offset) {
                        pin.check(&offset, PortDir::Input, AxiWidth::Address, base_addr)?;
                    }
                    backend.port(offset).into_owned()
                } else {
                    String::new()
                };
                args.mmaps.push(MmapArg {
                    name: &arg.name,
                    ident: ident(arg),
                    offset_port,
                    axi,
                    data_width: *data_width,
                    addr_width: *addr_width,
                    base_addr,
                    last,
                    registers,
                });
            }
            ArgKind::Scalar { width } => {
                let registers = required(arg)?;
                args.scalars.push(ScalarArg {
                    port: pins.scalar(&arg.name).unwrap_or(&arg.name).to_owned(),
                    registers,
                    width: (*width).max(1),
                    bytes: normalized_scalar_bytes(
                        *width,
                        ctx.scalars.get(&arg.id).map(Vec::as_slice),
                    ),
                });
            }
            ArgKind::Stream { width, dir, .. } => {
                let writes = *dir == StreamDir::Out;
                let base = arg.port.as_deref().unwrap_or(&arg.name);
                let width_bytes = data_bytes(&arg.name, *width)?;
                let mut payload_width_bits = width_bytes * 8;
                let [data, valid, ready, last] = if hls {
                    let suffix = tapa_protocol::stream_ports(writes)[0].suffix;
                    let mut group = primary(arg, writes, None).ok_or_else(|| {
                        CosimError::Metadata(format!(
                            "cannot resolve complete HLS FIFO for '{base}{suffix}' in DUT '{}'",
                            spec.top_name
                        ))
                    })?;
                    claim(group)?;
                    if writes {
                        // Writers offer on write, readers on empty_n.
                        group.swap(1, 2);
                    } else {
                        inputs.push((arg, group[0].strip_suffix(suffix).unwrap()));
                    }
                    payload_width_bits =
                        dut.fifo_payload_bits(&spec.top_name, group[0], payload_width_bits)?;
                    let [data, valid, ready] = group.map(|pin| backend.port(pin).into_owned());
                    [data, valid, ready, String::new()]
                } else {
                    axis_ports(writes).map(|pin| backend.signal(base, pin.suffix))
                };
                let s = StreamArg {
                    name: &arg.name,
                    ident: ident(arg),
                    data,
                    valid,
                    ready,
                    last,
                    peek: None,
                    width_bytes,
                    payload_width_bits,
                };
                match dir {
                    StreamDir::In => args.inputs.push(s),
                    StreamDir::Out => args.outputs.push(s),
                }
            }
        }
    }
    // Even an inferred primary owns its pins before any optional peek.
    primaries.extend(inputs.iter().map(|&(_, base)| (base, false)));
    let peek = dut.fifo_groups(&pins, &fifos, &primaries);
    for ((arg, base), stream) in inputs.into_iter().zip(&mut args.inputs) {
        if let Some(group @ [pin, valid, _]) = peek(arg, false, Some(base)) {
            claim(group)?;
            let width = stream.payload_width_bits + 1;
            if dut.width(pin) != Some(width) {
                return Err(CosimError::Metadata(format!(
                    "HLS peek port '{pin}' must match the {width}-bit stream port '{base}{}'",
                    tapa_protocol::ISTREAM_PORTS[0].suffix
                )));
            }
            stream.peek = Some((
                backend.port(pin).into_owned(),
                backend.port(valid).into_owned(),
            ));
        }
    }
    args.required_control_width = tapa_protocol::control_register_end(registers)
        .map_err(CosimError::Metadata)?
        .unwrap_or(0xf)
        .bit_width();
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
    Verilator(&'a verilator::Header<'a>),
}

impl Backend<'_> {
    fn pin<'a>(&'a self, dut: &Dut<'a>, name: &str) -> Option<Pin<'a>> {
        match self {
            Self::Xsim => None,
            Self::Verilator(h) => h.pin(name),
        }
        .or_else(|| dut.pin(name))
    }

    fn render(self, spec: &KernelSpec, ctx: &CosimContext) -> Result<String> {
        // Keep only resolved pin widths while rendering the testbench.
        let args;
        let testbench = {
            let top;
            let (dut, control_width) = match self {
                Self::Verilator(pins) if spec.mode == Mode::Vitis && !pins.ports.is_empty() => {
                    (Dut::default(), pins.width("s_axi_control_AWADDR"))
                }
                Self::Xsim | Self::Verilator(..) => {
                    top = Dut::read(spec);
                    let dut = Dut::parse(&top);
                    let width = dut.parameter("C_S_AXI_CONTROL_ADDR_WIDTH");
                    (dut, width)
                }
            };
            args = classify_args(spec, ctx, &dut, self)?;
            let required_control_width = args.required_control_width;
            let width = control_width.unwrap_or_else(|| required_control_width.max(8));
            if spec.mode == Mode::Vitis && width < required_control_width {
                return Err(CosimError::Metadata(format!(
                    "packaged control address port is {width} bits, but register offsets require {required_control_width} bits"
                )));
            }
            Testbench {
                spec,
                control: !spec.rings.is_empty(),
                control_addr_width: width,
                backend: self,
                args: &args,
                buses: mmap_buses(&args, &dut, &spec.mode, self)?,
            }
        };
        testbench
            .render()
            .map_err(|e| CosimError::Metadata(format!("template render failed: {e}")))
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
    /// Highest byte address the master must be able to express.
    last: u64,
    registers: RangeInclusive<u32>,
}

/// Reads count ARLEN, writes retire on WLAST and both increment by
/// SIZE. Burst-type pins and AWLEN are only useful for the waveform.
fn simulated(pin: &AxiPort) -> bool {
    pin.tie_off.is_none() && !matches!(pin.suffix, "_AWLEN" | "_ARBURST" | "_AWBURST")
}

fn axi_signals() -> impl Iterator<Item = &'static AxiPort> {
    tapa_protocol::m_axi_ports().filter(|pin| simulated(pin))
}

/// One handshake and queue set per physical port. Arguments retain their
/// own registers and buffers in host order, independent of bus grouping.
struct MmapBus<'a> {
    port: &'a MmapArg<'a>,
    bytes: usize,
    // XSim needs constant interface parameters for each ID channel.
    read_id: Option<u32>,
    write_id: Option<u32>,
    // XSim spells out escaped pins and incomplete sets of waveform outputs.
    explicit: Option<Vec<&'static AxiPort>>,
    // Ascending by base. Both simulators fall back to the first region
    // below its base, then check the selected buffer's bounds.
    regions: Vec<&'a MmapArg<'a>>,
}

fn mmap_buses<'a>(
    args: &'a Arguments<'a>,
    dut: &Dut,
    mode: &Mode,
    backend: Backend,
) -> Result<Vec<MmapBus<'a>>> {
    // Emit buses in the order of their first argument.
    let mut groups: IndexMap<_, Vec<_>> = IndexMap::new();
    for arg in &args.mmaps {
        groups.entry(arg.axi.as_ref()).or_default().push(arg);
    }
    if *mode == Mode::Hls {
        // Preserve diagnostics in master order, then channel order.
        let clashes = args.scalars.iter().filter_map(|scalar| {
            let pin = scalar.port.as_str();
            let bus = groups.get_index_of(pin.rsplit_once('_')?.0)?;
            let signal = axi_signals().position(|p| pin.ends_with(p.suffix))?;
            Some((bus, signal, pin))
        });
        if let Some((_, _, pin)) = clashes.min() {
            return Err(CosimError::Metadata(format!(
                "AXI pin '{pin}' is also bound to a scalar"
            )));
        }
    }
    let mut buses = Vec::with_capacity(groups.len());
    for mut regions in groups.into_values() {
        let port = regions[0];
        let last = regions.iter().map(|a| a.last).max().unwrap();
        let mut widths = tapa_protocol::AxiWidths::default();
        let mut name = port.axi.to_string();
        for pin in axi_signals() {
            let rule = pin.width_rule();
            name.truncate(port.axi.len());
            name.push_str(pin.suffix);
            // XML fixes its own data width. A ZIP needs a resolvable
            // declaration even when Verilator also supplied a header.
            let data = matches!(rule, AxiWidth::Data | AxiWidth::Strobe);
            let source = if data && *mode == Mode::Hls {
                dut.pin(&name)
            } else {
                backend.pin(dut, &name)
            };
            let Some(declared) = source else { continue };
            declared.check(&name, pin.direction, rule, last)?;
            if !data || *mode == Mode::Hls {
                let bits = declared.bits.and_then(|n| u32::try_from(n).ok());
                widths
                    .observe(declared.name, rule, bits)
                    .map_err(CosimError::Metadata)?;
            }
        }
        let width = widths.data_width().map_err(CosimError::Metadata)?;
        let bytes = data_bytes(port.name, width.unwrap_or(port.data_width))?;
        regions.sort_unstable_by_key(|arg| arg.base_addr);
        for [a, b] in regions.array_windows() {
            if (width.is_none() && a.data_width != b.data_width)
                || a.addr_width != b.addr_width
                || a.base_addr == b.base_addr
            {
                return Err(CosimError::Metadata(format!(
                    "arguments {:?} and {:?} on {:?} need the same bus widths and distinct base addresses",
                    a.name, b.name, port.axi
                )));
            }
        }
        buses.push(MmapBus {
            port,
            bytes,
            read_id: widths.ids[0],
            write_id: widths.ids[1],
            explicit: match backend {
                Backend::Xsim => xsim::explicit_pins(dut, &port.axi),
                Backend::Verilator(_) => None,
            },
            regions,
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
    /// Exact RTL payload bits, excluding the HLS FIFO's `EoT` bit.
    payload_width_bits: usize,
}

#[cfg(test)]
#[path = "../../../../tapa-core/tapa-ir/tests/common/direct_offsets.rs"]
mod direct_offsets;

#[cfg(test)]
mod tests {
    use super::{classify_args, CosimContext, Dut, KernelSpec, Mode, StreamDir};
    use crate::fixtures::{mmap, scalar, stream32};

    fn scalar_spec(mode: Mode) -> KernelSpec {
        KernelSpec::new("Top".into(), mode, vec![scalar(0, "n", 32)])
    }

    fn classify<'a>(spec: &'a KernelSpec, dut: &Dut) -> crate::error::Result<super::Arguments<'a>> {
        classify_args(spec, &CosimContext::default(), dut, super::Backend::Xsim)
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
        let spec = scalar_spec(Mode::Vitis);
        let mut registers = std::collections::BTreeMap::new();
        let mut bind = |pin: &str, offset| {
            registers.insert(pin.to_owned(), offset);
            super::register_lookup(&registers)(&spec.args[0], "n")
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
            "module Top(output m_axi_gmem_ARADDR, input [31:0] rx_TDATA, RX_TDATA,
                        left_TDATA, right_TDATA, output [31:0] sink_TDATA); endmodule",
        )
        .unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        super::resolve_interfaces(&mut spec).unwrap();
        spec.args[0].register = crate::metadata::Register::Decoded(0x10);
        let pins = super::verilator::Header::default();
        for backend in [super::Backend::Xsim, super::Backend::Verilator(&pins)] {
            let args = classify_args(&spec, &CosimContext::default(), &Dut::default(), backend)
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
        for (name, port, duplicate) in [
            ("a_b", "right", "host stream 'a_b'"),
            ("other", "LEFT", "AXIS port 'left'"),
            ("left", "foreign", "AXIS port 'left'"),
        ] {
            spec.args[4].name = name.into();
            spec.args[4].port = Some(port.into());
            let error = super::resolve_interfaces(&mut spec)
                .unwrap_err()
                .to_string();
            assert!(error.contains(duplicate), "{error}");
        }
    }

    #[test]
    fn inferred_primaries_own_their_pins_before_optional_peeks() {
        let fifo = |p: &str| format!("input [32:0] {p}_dout; input {p}_empty_n; output {p}_read;");
        let spec = |other| {
            KernelSpec::new(
                "Top".into(),
                Mode::Hls,
                vec![
                    stream32(0, "q_s", StreamDir::In, 16),
                    stream32(1, other, StreamDir::In, 16),
                ],
            )
        };
        let Err(error) = classify(&spec("q_V_s"), &Dut::parse(&fifo("q_V"))) else {
            panic!("one read strobe would consume both host inputs");
        };
        assert!(error.to_string().contains("q_V_dout"), "{error}");

        let ports = [fifo("q_s"), fifo("q_peek")].concat();
        let mut spec = spec("q_peek_s");
        for _ in 0..2 {
            let args = classify(&spec, &Dut::parse(&ports)).unwrap();
            assert!(args.inputs.iter().all(|arg| arg.peek.is_none()));
            assert_ne!(args.inputs[0].data, args.inputs[1].data);
            spec.args.reverse();
        }
    }

    #[test]
    fn numbered_fifo_keeps_its_host_name_and_excludes_other_scalar_pins() {
        let args = vec![
            scalar(0, "din_s", 32),
            scalar(1, "din_peek_dout", 32),
            stream32(2, "din_s", StreamDir::In, 16),
        ];
        let spec = KernelSpec::new("Top".into(), Mode::Hls, args);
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
    /// a parameter. Resolve each present data pin before sizing the bus.
    #[test]
    fn hls_mmap_lanes_follow_the_master_width() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Hls, vec![mmap(0, "src", 96)]);
        spec.args[0].register = crate::metadata::Register::Decoded(0x10);
        let measure = |spec: &KernelSpec, code: &str| {
            let dut = Dut::parse(code);
            let args = classify(spec, &dut)?;
            super::mmap_buses(&args, &dut, &spec.mode, super::Backend::Xsim)
                .map(|buses| buses[0].bytes)
        };
        for (mode, range, bytes) in [
            (Mode::Hls, "127:0", 16),
            (Mode::Hls, "128 - 1:0", 16),
            (Mode::Hls, "(1_28 - 1):0", 16),
            (Mode::Hls, "(BUS)-1:0", 16),
            (Mode::Hls, "C_M_AXI_SRC_DATA_WIDTH - 1:0", 16),
            (Mode::Hls, "DATA_BITS-1:0", 16),
            (Mode::Hls, "CUSTOM_WIDTH - 1:0", 16),
            (Mode::Hls, "8'h10*8 - 1:0", 16),
            (Mode::Hls, "$clog2(8'd129)*16 - 1:0", 16),
            (Mode::Hls, "8'o20*8 - 1:0", 16),
            (Mode::Hls, r"\8'h10 - 1:0", 8),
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
                 parameter DATA_BITS = 128, BASE = 4, \127 = 131, \8'h10 = 64;
                 generate if (1) begin : inner
                     localparam CUSTOM_WIDTH = 256;
                 end endgenerate"
            );
            assert_eq!(measure(&spec, &code).unwrap(), bytes);
        }

        spec.mode = Mode::Hls;
        let lanes = |pins: &str| {
            let code = format!("input [63:0] src_r; {pins}");
            measure(&spec, &code)
        };
        assert_eq!(lanes("").unwrap(), 12);
        assert_eq!(
            lanes(r"input signed [127:0] other, \m_axi_src_RDATA ;").unwrap(),
            16
        );
        assert_eq!(lanes("output [1:0][63:0] m_axi_src_WDATA;").unwrap(), 16);
        for (pins, needle) in [
            (
                "parameter BUS=$bits(int)*4; input [BUS-1:0] m_axi_src_RDATA; output [127:0] m_axi_src_WDATA;",
                "m_axi_src_RDATA",
            ),
            (
                "parameter signed [7:0] BUS=128; output [BUS-1:0] m_axi_src_WDATA;",
                "m_axi_src_WDATA",
            ),
            (
                "output [7:0] m_axi_src_WSTRB; input [127:0] m_axi_src_RDATA;",
                "m_axi_src_WSTRB",
            ),
            ("output [9:0] m_axi_src_ARID; input [4:0] m_axi_src_RID;", "conflicting ID widths on `m_axi_src`"),
            ("input [127:0] m_axi_src_WDATA;", "wrong direction"),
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
                "conflicting data widths on `m_axi_src`",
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
            .map(|(id, name)| scalar(id, name, 32))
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

    #[test]
    fn a_scalar_must_have_its_own_pin_beside_an_axi_master() {
        let pin = "m_axi_data_RDATA";
        let spec = KernelSpec::new(
            "Top".into(),
            Mode::Hls,
            vec![mmap(0, "data", 32), scalar(1, pin, 32)],
        );
        let ports = format!(
            "input [63:0] data_offset; output [63:0] m_axi_data_ARADDR; input [31:0] {pin};"
        );
        let dut = Dut::parse(&ports);
        let args = classify(&spec, &dut).unwrap();
        let Err(err) = super::mmap_buses(&args, &dut, &spec.mode, super::Backend::Xsim) else {
            panic!("shared AXI scalar")
        };
        assert!(err.to_string().contains(pin), "{err}");
        let distinct = format!("{ports} input [31:0] {pin}_r;");
        let args = classify(&spec, &Dut::parse(&distinct)).unwrap();
        assert_eq!(args.scalars[0].port, "m_axi_data_RDATA_r");
    }

    /// HLS 2025.2 numbers the pointer after the reserved scalar spellings.
    #[test]
    fn hls_scalar_aliases_do_not_drive_a_direct_offset() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Hls, vec![mmap(0, "data", 32)]);
        for (id, name) in (1..).zip(["data_offset", "data_r", "data_r1", "data_r2"]) {
            spec.args.push(scalar(id, name, 32));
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
        spec.args.push(scalar(5, "data_offset_tapa", 32));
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
            "`define OTHER \\\n  module Top(input m_axi_mem_ARID); endmodule\n",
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
            parameter [2:0] N=4, BAD=12; parameter signed FLIP=N;
            input [PAYLOAD-1:0] q_dout; output [ID-1:0] m_axi_mem_ARID;
            input [BAD-1:0] clipped; input [FLIP+2:0] negative;",
        );
        assert_eq!(dut.width("q_dout"), Some(33));
        assert_eq!(dut.width("m_axi_mem_ARID"), Some(7));
        assert_eq!(dut.parameter("CTRL"), Some(9));
        assert_eq!(dut.width("clipped"), None); // BAD stores 4.
        assert_eq!(dut.width("negative"), None); // FLIP stores -4.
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
