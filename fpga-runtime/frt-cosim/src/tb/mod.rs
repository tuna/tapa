pub(crate) mod names;
pub mod verilator;
pub mod xsim;

use regex_lite::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;
use tapa_protocol::{HlsPins, PortDir};

use crate::error::{CosimError, Result};
use crate::metadata::{memory_groups, normalized_scalar_bytes, ArgKind, ArgSpec, KernelSpec, Mode};

pub(crate) struct ScalarWord {
    pub reg_offset: u32,
    pub value_u32: u32,
}

/// Resolve the AXI-lite register offset an arg's value is written to.
///
/// Vitis-mode testbenches program args through the `s_axi_control`
/// register file, so a missing map entry there means every such write
/// would land on offset 0 and silently corrupt the kernel state — hard
/// error instead. HLS-mode testbenches drive the ports directly and
/// never touch the register file, so no offset is fine.
fn required_register_offset(spec: &KernelSpec, arg: &ArgSpec) -> Result<u32> {
    match arg.register_offset(&spec.scalar_register_map) {
        Some(offset) => arg.check_register_offset(offset),
        None if spec.mode == Mode::Hls => Ok(0),
        None => Err(CosimError::Metadata(format!(
            "no control register offset for arg {:?}: the s_axi control register map is \
             missing or incomplete (the map is read from packaged Verilog named \
             *_control_s_axi.v or s_axi_control.v)",
            arg.name
        ))),
    }
}

/// Inspect only the DUT, once, for both simulation backends. HLS writes
/// both ANSI headers and old-style direction declarations after the header.
#[derive(Default)]
struct Dut {
    ports: HashMap<String, (usize, Option<PortDir>)>,
    control_width: Option<u32>,
}

impl Dut {
    fn read(spec: &KernelSpec) -> Self {
        Self::find(
            spec.verilog_files
                .iter()
                .filter_map(|path| std::fs::read_to_string(path).ok()),
            &spec.top_name,
        )
    }

    fn find(files: impl IntoIterator<Item = String>, top: &str) -> Self {
        static MASK: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?s)"(?:\\.|[^"\\])*"|//[^\r\n]*|/\*.*?\*/"#).unwrap());
        static MODULE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\bmodule\s+(\\\S+|[^\s(#;]+)").unwrap());
        static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bendmodule\b").unwrap());
        for file in files {
            if !file.contains(top) {
                continue;
            }
            let code = MASK.replace_all(&file, " ");
            for decl in MODULE.captures_iter(&code) {
                if decl[1].trim_start_matches('\\') == top {
                    let body = &code[decl.get(0).unwrap().end()..];
                    return Self::parse(END.find(body).map_or(body, |end| &body[..end.start()]));
                }
            }
        }
        Self::default()
    }

    fn parse(code: &str) -> Self {
        static CONTROL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\bC_S_AXI_CONTROL_ADDR_WIDTH\s*=\s*([0-9]+)").unwrap());
        // Restrict direction keywords to the module interface. Ignore function
        // and task signatures, and tokenize escaped pin names as one unit.
        static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?s)\b(?:function|task)\b.*?\bend(?:function|task)\b|\\\S+|\[[^\]]*\]|[A-Za-z_$][A-Za-z0-9_$]*|[,;)=]").unwrap()
        });
        static RANGE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^\[\s*(\d+)\s*:\s*0\s*\]$").unwrap());

        let control_width = CONTROL.captures(code).and_then(|c| c[1].parse().ok());
        let mut ports = HashMap::new();
        let (mut direction, mut width, mut name) = (None, 1, "");
        for token in TOKEN.find_iter(code).map(|m| m.as_str()) {
            match token {
                "input" | "output" | "inout" => {
                    direction = Some(token);
                    width = 1;
                    name = "";
                }
                "," | ";" | ")" | "=" => {
                    if let Some(dir) = direction.filter(|_| !name.is_empty()) {
                        let port_dir = match dir {
                            "input" => Some(PortDir::Input),
                            "output" => Some(PortDir::Output),
                            _ => None,
                        };
                        ports.entry(name.to_owned()).or_insert((width, port_dir));
                    }
                    name = "";
                    // Comma-separated names share the last direction and packed range.
                    if token != "," {
                        direction = None;
                    }
                }
                _ if direction.is_none() => {}
                _ if token.starts_with('[') => {
                    width = RANGE
                        .captures(token)
                        .and_then(|c| c[1].parse::<usize>().ok()?.checked_add(1))
                        .unwrap_or(1);
                }
                _ => name = token.trim_start_matches('\\'),
            }
        }
        Self {
            ports,
            control_width,
        }
    }

    fn width(&self, name: &str) -> Option<usize> {
        self.ports
            .get(name.trim_start_matches('\\').trim_end())
            .map(|&(width, _)| width)
    }

    fn has_peek(&self, name: &str, pins: &HlsPins<'_>) -> bool {
        tapa_protocol::ISTREAM_PORTS
            .iter()
            .filter(|pin| pin.direction == PortDir::Input)
            .all(|pin| {
                let name = format!("{name}{}", pin.suffix);
                !pins.is_scalar(&name) && self.width(&name).is_some()
            })
    }

    fn pins<'a>(&'a self, spec: &'a KernelSpec) -> HlsPins<'a> {
        use crate::metadata::{StreamDir, StreamProtocol};
        if spec.mode == Mode::Vitis {
            return HlsPins::default();
        }
        let is_fifo = |base: &str, writes: bool| {
            spec.args.iter().any(|arg| {
                let ArgKind::Stream {
                    dir,
                    protocol: StreamProtocol::ApFifo,
                    ..
                } = &arg.kind
                else {
                    return false;
                };
                (*dir == StreamDir::Out) == writes
                    && (arg.name == base || (!writes && names::infer_peek_name(&arg.name) == base))
            })
        };
        HlsPins::new(
            spec.args
                .iter()
                .filter(|arg| matches!(arg.kind, ArgKind::Scalar { .. }))
                .map(|arg| arg.name.as_str()),
            self.ports
                .iter()
                .map(|(name, &(_, dir))| (name.as_str(), dir)),
            is_fifo,
        )
    }

    fn direct_offset(&self, name: &str, pins: &HlsPins<'_>) -> Result<String> {
        let [conventional, renamed] = match tapa_protocol::direct_offset_port(name, |pin| {
            !pins.is_scalar(pin) && self.ports.contains_key(pin)
        }) {
            Ok(pin) => return Ok(pin),
            Err(candidates) => candidates,
        };
        let inputs = self
            .ports
            .iter()
            .filter(|(_, (_, dir))| *dir == Some(PortDir::Input))
            .map(|(name, _)| name.as_str());
        if let Some(alias) = pins.renamed_input(name, inputs) {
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

/// Vitis HLS can describe `M_AXI_GMEM` in XML and emit `m_axi_gmem` in
/// Verilog. Resolve explicit XML ports before both placement and rendering.
/// Exact spellings win. Only a unique match can establish different case.
pub(crate) fn resolve_interfaces(spec: &mut KernelSpec) {
    if spec.mode == Mode::Hls {
        return;
    }
    let dut = Dut::read(spec);
    let mut aliases = HashMap::new();
    for pin in dut.ports.keys() {
        if let Some((base, suffix @ ("ARADDR" | "TDATA"))) = pin.rsplit_once('_') {
            aliases
                .entry((suffix, base.to_ascii_lowercase()))
                .and_modify(|found| *found = None)
                .or_insert(Some(base));
        }
    }
    for arg in &mut spec.args {
        let Some(port) = &mut arg.port else { continue };
        let (prefix, suffix) = match arg.kind {
            ArgKind::Mmap { .. } => (tapa_protocol::M_AXI_PREFIX, "ARADDR"),
            ArgKind::Stream { .. } => ("", "TDATA"),
            ArgKind::Scalar { .. } => continue,
        };
        if dut.ports.contains_key(&format!("{port}_{suffix}")) {
            continue;
        }
        match aliases.get(&(suffix, port.to_ascii_lowercase())) {
            Some(Some(base)) => (*base).clone_into(port),
            // Some foreign XML labels have no matching interface. Retain
            // the conventional name only if that pin exists on the DUT.
            None if dut
                .ports
                .contains_key(&format!("{prefix}{}_{suffix}", arg.name)) =>
            {
                arg.port = None;
            }
            _ => {}
        }
    }
}

/// The four groups [`classify_args`] sorts a spec's args into:
/// mmaps, scalars, input streams, output streams.
type ClassifiedArgs = (Vec<MmapArg>, Vec<ScalarArg>, Vec<StreamArg>, Vec<StreamArg>);

fn classify_args(
    spec: &KernelSpec,
    scalar_values: &HashMap<u32, Vec<u8>>,
    dut: &Dut,
    base_addresses: &HashMap<String, u64>,
    naming: Naming,
    literal: fn(u32, &[u8]) -> String,
) -> Result<ClassifiedArgs> {
    use crate::metadata::{StreamDir, StreamProtocol};
    use names::infer_peek_name;

    let pins = dut.pins(spec);
    let mut mmaps = vec![];
    let mut scalars = vec![];
    let mut streams_in = vec![];
    let mut streams_out = vec![];

    for arg in &spec.args {
        match &arg.kind {
            ArgKind::Mmap {
                data_width,
                addr_width,
            } => {
                let offset = required_register_offset(spec, arg)?;
                let pin = match spec.mode {
                    Mode::Hls => dut.direct_offset(&arg.name, &pins)?,
                    Mode::Vitis => String::new(),
                };
                mmaps.push(MmapArg {
                    name: arg.name.clone(),
                    ident: (naming.ident)(&arg.name),
                    offset_port: (naming.port)(&pin),
                    axi: arg.memory_port().into_owned(),
                    data_width: *data_width,
                    addr_width: *addr_width,
                    base_addr: base_addresses.get(&arg.name).copied().unwrap_or(0),
                    reg_offset_lo: offset,
                    reg_offset_hi: offset + 4,
                });
            }
            ArgKind::Scalar { width } => {
                let offset = required_register_offset(spec, arg)?;
                let bytes =
                    normalized_scalar_bytes(*width, scalar_values.get(&arg.id).map(Vec::as_slice));
                let pin = pins.scalar(&arg.name).unwrap_or(&arg.name);
                scalars.push(ScalarArg::new(
                    naming,
                    pin,
                    literal(*width, &bytes),
                    offset,
                    &bytes,
                ));
            }
            ArgKind::Stream {
                width,
                dir,
                protocol,
                ..
            } => {
                let w = (*width as usize).div_ceil(8);
                let axis = *protocol == StreamProtocol::Axis;
                let base = arg.port.as_deref().unwrap_or_else(|| pins.fifo(&arg.name));
                let peek = (spec.mode == Mode::Hls && *dir == StreamDir::In)
                    .then(|| pins.fifo(&infer_peek_name(&arg.name)).to_owned())
                    .filter(|cand| dut.has_peek(cand, &pins));
                let payload_width_bits = if spec.mode == Mode::Hls && !axis {
                    let suffix = if *dir == StreamDir::In {
                        "_dout"
                    } else {
                        "_din"
                    };
                    let data_port = format!("{base}{suffix}");
                    // A scalar or unresolved symbolic range is reported as one
                    // bit by the declaration probe; neither describes a positive
                    // payload plus its EoT bit. Host storage width cannot replace
                    // the missing RTL width (u<7> occupies eight host bits).
                    let aggregate_width = dut.width(&data_port)
                        .filter(|width| *width >= 2)
                        .ok_or_else(|| CosimError::Metadata(format!(
                            "cannot resolve payload/EoT width of HLS stream port '{data_port}' in DUT '{}'",
                            spec.top_name
                        )))?;
                    if aggregate_width - 1 > w * 8 {
                        return Err(CosimError::Metadata(format!(
                            "HLS stream port '{data_port}' has {} payload bits, but its host frame holds only {}",
                            aggregate_width - 1, w * 8
                        )));
                    }
                    if let Some(peek_name) = &peek {
                        let peek_port = format!("{peek_name}_dout");
                        if dut.width(&peek_port) != Some(aggregate_width) {
                            return Err(CosimError::Metadata(format!(
                                "HLS peek port '{peek_port}' must match the {aggregate_width}-bit stream port '{data_port}'"
                            )));
                        }
                    }
                    aggregate_width - 1
                } else {
                    w * 8
                };
                let s = StreamArg::new(naming, &arg.name, base, w, payload_width_bits, peek, axis);
                match dir {
                    StreamDir::In => streams_in.push(s),
                    StreamDir::Out => streams_out.push(s),
                }
            }
        }
    }
    Ok((mmaps, scalars, streams_in, streams_out))
}

/// How one backend spells the two kinds of name a testbench needs.
#[derive(Clone, Copy)]
pub(crate) struct Naming {
    /// A bare identifier safe to embed in generated variable names.
    pub ident: fn(&str) -> String,
    /// A reference to a port the packaged RTL already declares, in the
    /// backend's own syntax (escaped Verilog, a C++ member name, …).
    pub port: fn(&str) -> String,
}

impl Naming {
    /// The backend spelling of the port named `{name}{suffix}`.
    fn signal(self, name: &str, suffix: &str) -> String {
        (self.port)(&format!("{name}{suffix}"))
    }
}

/// Stream signal names for a single stream port.
pub(crate) struct StreamSignals {
    pub empty_n: String,
    pub dout: String,
    pub din: String,
    pub read: String,
    pub full_n: String,
    pub write: String,
    pub tdata: String,
    pub tvalid: String,
    pub tready: String,
    pub tlast: String,
    pub peek_empty_n: String,
    pub peek_dout: String,
}

impl StreamSignals {
    fn new(name: &str, peek_name: &str, naming: Naming) -> Self {
        Self {
            empty_n: naming.signal(name, "_empty_n"),
            dout: naming.signal(name, "_dout"),
            din: naming.signal(name, "_din"),
            read: naming.signal(name, "_read"),
            full_n: naming.signal(name, "_full_n"),
            write: naming.signal(name, "_write"),
            tdata: naming.signal(name, "_TDATA"),
            tvalid: naming.signal(name, "_TVALID"),
            tready: naming.signal(name, "_TREADY"),
            tlast: naming.signal(name, "_TLAST"),
            peek_empty_n: naming.signal(peek_name, "_empty_n"),
            peek_dout: naming.signal(peek_name, "_dout"),
        }
    }
}

/// One mmap argument as both testbench templates see it.
pub(crate) struct MmapArg {
    /// Raw argument name, as the host runtime knows it.
    pub name: String,
    /// Backend identifier used to name this argument's generated state.
    pub ident: String,
    /// Backend spelling of the direct-offset scalar port (`<name>_offset`,
    /// or `<name>_r` on Vitis HLS 2025.1+ modules).
    pub offset_port: String,
    /// Unescaped M-AXI bus name. Escaped Verilog includes the pin suffix
    /// inside the escape, while C++ member names share a mangled prefix.
    pub axi: String,
    pub data_width: u32,
    pub addr_width: u32,
    pub base_addr: u64,
    pub reg_offset_lo: u32,
    pub reg_offset_hi: u32,
}

impl MmapArg {
    fn data_width_bytes(&self) -> usize {
        (self.data_width as usize).div_ceil(8)
    }
}

/// One handshake and queue set per physical port. Arguments retain their
/// own registers and buffers in host order, independent of bus grouping.
struct MmapBus<'a> {
    port: &'a MmapArg,
    regions: Vec<&'a MmapArg>,
}

fn mmap_buses(args: &[MmapArg]) -> Result<Vec<MmapBus<'_>>> {
    let groups = memory_groups(args.iter().map(|arg| (arg.axi.as_str().into(), arg)));
    let mut buses = Vec::with_capacity(groups.len());
    for mut regions in groups {
        let port = regions[0];
        regions.sort_unstable_by_key(|arg| arg.base_addr);
        for pair in regions.windows(2) {
            let (a, b) = (pair[0], pair[1]);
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
        buses.push(MmapBus { port, regions });
    }
    Ok(buses)
}

impl MmapBus<'_> {
    /// Select the region with greatest base at or below the beat address.
    /// Each selected region checks the actual buffer bounds, including gaps.
    fn select(&self, base: fn(u64) -> String, region: fn(&MmapArg) -> String) -> String {
        use std::fmt::Write;
        if self.regions.len() == 1 {
            return region(self.port);
        }
        let mut expr = String::from("(");
        for arg in self.regions[1..].iter().rev() {
            write!(expr, "addr >= {} ? {} : ", base(arg.base_addr), region(arg)).unwrap();
        }
        write!(expr, "{})", region(self.regions[0])).unwrap();
        expr
    }
}

/// One scalar argument as both testbench templates see it.
pub(crate) struct ScalarArg {
    /// Backend spelling of the DUT port carrying this scalar.
    pub port: String,
    /// The value, spelled in the template's own language.
    pub value: String,
    /// The `s_axi_control` writes that program the value.
    pub words: Vec<ScalarWord>,
}

impl ScalarArg {
    fn new(naming: Naming, name: &str, value: String, reg_offset: u32, bytes: &[u8]) -> Self {
        Self {
            port: (naming.port)(name),
            value,
            words: scalar_words(reg_offset, bytes),
        }
    }
}

/// One stream argument as both testbench templates see it.
pub(crate) struct StreamArg {
    /// Raw argument name, as the host runtime knows it.
    pub name: String,
    /// Backend identifier used to name this argument's generated state.
    pub ident: String,
    pub sig: StreamSignals,
    /// Payload storage bytes in the host frame, before its EoT/TLAST byte.
    pub width_bytes: usize,
    /// Exact RTL payload bits, excluding the `ApFifo` `EoT` bit.
    pub payload_width_bits: usize,
    /// Total bytes passed to/from the DPI function. Always `width_bytes + 1`:
    /// the extra byte carries the EOS/TLAST flag. For AXIS streams this maps
    /// to TLAST; for `ApFifo` streams it maps to the MSB of the `dout`/`din`
    /// port.
    pub dpi_width_bytes: usize,
    /// True when the stream uses AXI-Stream (Vitis mode).
    pub axis: bool,
    /// True when the RTL declares the companion peek ports.
    pub has_peek: bool,
}

impl StreamArg {
    fn new(
        naming: Naming,
        name: &str,
        base: &str,
        width_bytes: usize,
        payload_width_bits: usize,
        peek: Option<String>,
        axis: bool,
    ) -> Self {
        let peek_name = peek.unwrap_or_default();
        Self {
            name: name.to_owned(),
            ident: (naming.ident)(name),
            sig: StreamSignals::new(base, &peek_name, naming),
            width_bytes,
            payload_width_bits,
            dpi_width_bytes: width_bytes + 1,
            axis,
            has_peek: !peek_name.is_empty(),
        }
    }
}

/// Minimum width needed to address every AXI-Lite control register programmed
/// by a testbench, including the fixed interrupt/control registers through 0x0c.
pub(crate) fn control_addr_width(mmap_args: &[MmapArg], scalar_args: &[ScalarArg]) -> u32 {
    let mmap_offsets = mmap_args
        .iter()
        .flat_map(|arg| [arg.reg_offset_lo, arg.reg_offset_hi]);
    let scalar_offsets = scalar_args
        .iter()
        .flat_map(|arg| arg.words.iter().map(|word| word.reg_offset));
    let max_offset = mmap_offsets
        .chain(scalar_offsets)
        .max()
        .unwrap_or(0)
        .max(0x0c);
    max_offset.bit_width()
}

pub(crate) fn scalar_words(base_offset: u32, bytes: &[u8]) -> Vec<ScalarWord> {
    let mut words = Vec::new();
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let mut raw = [0u8; 4];
        raw[..chunk.len()].copy_from_slice(chunk);
        words.push(ScalarWord {
            reg_offset: base_offset + (i as u32) * 4,
            value_u32: u32::from_le_bytes(raw),
        });
    }
    words
}

#[cfg(test)]
mod tests {
    use super::{classify_args, Dut, KernelSpec, Mode};
    use crate::metadata::{ArgKind, ArgSpec};
    use std::collections::HashMap;

    fn scalar_spec(mode: Mode, register_map: HashMap<String, u32>) -> KernelSpec {
        KernelSpec {
            top_name: "Top".to_owned(),
            mode,
            args: vec![ArgSpec::new(
                0,
                "n".to_owned(),
                ArgKind::Scalar { width: 32 },
            )],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: register_map,
            host_tasks: Vec::new(),
            rings: Vec::new(),
        }
    }

    fn classify(spec: &KernelSpec, dut: &Dut) -> crate::error::Result<super::ClassifiedArgs> {
        let naming = super::Naming {
            ident: str::to_owned,
            port: str::to_owned,
        };
        classify_args(
            spec,
            &HashMap::new(),
            dut,
            &HashMap::new(),
            naming,
            |_, _| String::new(),
        )
    }

    fn classify_offsets(spec: &KernelSpec) -> crate::error::Result<Vec<u32>> {
        let (_, scalars, _, _) = classify(spec, &Dut::default())?;
        Ok(scalars
            .iter()
            .map(|scalar| scalar.words[0].reg_offset)
            .collect())
    }

    /// A Vitis-mode arg missing from the control register map must be
    /// an error: falling back to offset 0 writes every such scalar over
    /// the control registers and silently corrupts the cosimulation.
    #[test]
    fn missing_register_offset_is_an_error_in_vitis_mode() {
        let spec = scalar_spec(Mode::Vitis, HashMap::new());
        let error = classify_offsets(&spec).expect_err("offset 0 fallback must not happen");
        assert!(
            error.to_string().contains("control register offset"),
            "unexpected error: {error}"
        );
    }

    /// HLS-mode testbenches drive ports directly and never consult the
    /// register file, so an empty map stays fine there.
    #[test]
    fn missing_register_offset_is_fine_in_hls_mode() {
        let spec = scalar_spec(Mode::Hls, HashMap::new());
        assert_eq!(classify_offsets(&spec).expect("classify"), vec![0]);
    }

    #[test]
    fn register_offset_matches_verilog_name_case_insensitively() {
        let spec = scalar_spec(Mode::Vitis, HashMap::from([("N".to_owned(), 0x1c_u32)]));
        assert_eq!(classify_offsets(&spec).expect("classify"), [0x1c]);
    }

    #[test]
    fn register_offset_falls_back_to_offset_spelling() {
        let spec = scalar_spec(
            Mode::Vitis,
            HashMap::from([("n_offset".to_owned(), 0x1c_u32)]),
        );
        assert_eq!(classify_offsets(&spec).expect("classify"), vec![0x1c]);
    }

    #[test]
    fn xml_buses_bind_dut_pins_without_renaming_host_arguments() {
        let mut spec = crate::metadata::xo::parse_kernel_xml(
            r#"<kernel name="Top">
            <port name="rx" mode="read_only"/>
            <arg id="0" name="data" addressQualifier="1" port="M_AXI_GMEM"/>
            <arg id="1" name="source" addressQualifier="4" port="rx"/>
            <arg id="2" name="sink" addressQualifier="4" port="different_label"/>
        </kernel>"#,
        )
        .expect("kernel.xml");
        spec.scalar_register_map.insert("data".into(), 0x10);
        let rtl = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            rtl.path(),
            "module Top(output m_axi_gmem_ARADDR, input rx_TDATA, RX_TDATA, output sink_TDATA); endmodule",
        )
        .unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        super::resolve_interfaces(&mut spec);
        let (memory, _, streams, outputs) = classify(&spec, &Dut::default()).expect("arguments");
        assert_eq!(memory[0].name, "data");
        assert_eq!(memory[0].axi, "m_axi_gmem");
        assert_eq!(streams[0].name, "source");
        assert_eq!(streams[0].sig.tdata, "rx_TDATA");
        assert_eq!(outputs[0].sig.tdata, "sink_TDATA");
    }

    #[test]
    fn numbered_fifo_keeps_its_host_name_and_excludes_other_scalar_pins() {
        use crate::metadata::{StreamDir, StreamProtocol};
        let mut spec = scalar_spec(Mode::Hls, HashMap::new());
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
            input [32:0] din_s7_dout, din_peek_dout;
            input din_s7_empty_n, din_peek_empty_n;
            output din_s7_read, din_peek_read;";
        let (_, scalars, inputs, _) = classify(&spec, &Dut::parse(ports)).unwrap();
        assert_eq!(scalars[0].port, "din_s_r");
        assert_eq!(scalars[1].port, "din_peek_dout_r");
        assert_eq!(inputs[0].name, "din_s");
        assert_eq!(inputs[0].sig.dout, "din_s7_dout");
        assert_eq!(inputs[0].sig.peek_dout, "din_peek_dout");
        let partial = ports.replace(", din_peek_read", "");
        let (_, scalars, inputs, _) = classify(&spec, &Dut::parse(&partial)).unwrap();
        assert_eq!(scalars[1].port, "din_peek_dout");
        assert!(!inputs[0].has_peek, "a scalar is not a peek port");
        let ambiguous =
            format!("{ports} input [32:0] din_s9_dout; input din_s9_empty_n; output din_s9_read;");
        let Err(error) = classify(&spec, &Dut::parse(&ambiguous)) else {
            panic!("two complete FIFO aliases cannot select a unique stream");
        };
        assert!(error.to_string().contains("din_s_dout"), "{error}");
    }

    /// HLS 2025.2 numbers the pointer after the reserved scalar spellings.
    #[test]
    fn hls_scalar_aliases_do_not_drive_a_direct_offset() {
        let mut spec = scalar_spec(Mode::Hls, HashMap::new());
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
        let dut = Dut::parse(&format!("{ports} input [63:0] data_r3;"));
        let (mmaps, scalars, _, _) = classify(&spec, &dut).unwrap();
        assert_eq!(mmaps[0].offset_port, "data_r3");
        let signals = scalars.into_iter().map(|arg| arg.port).collect::<Vec<_>>();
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
    }

    fn unclaimed_offset(rtl: Vec<String>, name: &str) -> String {
        Dut::find(rtl, "m")
            .direct_offset(name, &tapa_protocol::HlsPins::default())
            .unwrap()
    }

    #[test]
    fn direct_offset_prefers_conventional_spelling() {
        let rtl = vec!["module m(mmap_offset);\ninput [63:0] mmap_offset;\nendmodule".to_owned()];
        assert_eq!(unclaimed_offset(rtl, "mmap"), "mmap_offset");
    }

    #[test]
    fn direct_offset_falls_back_to_vitis_2025_spelling() {
        let rtl = vec!["module m(mmap_r);\ninput [63:0] mmap_r;\nendmodule".to_owned()];
        assert_eq!(unclaimed_offset(rtl, "mmap"), "mmap_r");
    }

    #[test]
    fn direct_offset_defaults_to_conventional_when_neither_declared() {
        let rtl = vec!["module m(ap_clk);\ninput ap_clk;\nendmodule".to_owned()];
        assert_eq!(unclaimed_offset(rtl, "mmap"), "mmap_offset");
    }

    #[test]
    fn direct_offset_ignores_non_declaration_mentions() {
        // `mmap_offset` appearing only in a comment must not mask the
        // actually-declared 2025-style port.
        let rtl = vec![
            "// carries mmap_offset semantics\nmodule m(mmap_r);\ninput [63:0] mmap_r;\nendmodule"
                .to_owned(),
        ];
        assert_eq!(unclaimed_offset(rtl, "mmap"), "mmap_r");
    }

    #[test]
    fn port_declaration_scopes_widths_to_the_declarator() {
        let verilog = vec![concat!(
            "// output [7:0] m_axi_mem_ARID;\n",
            "/* input [15:0] comment_only; */\n",
            "(* note=\"input [20:0] s_axis_a_TDATA; http://x/*y*/\" *) module Top (\n",
            "    output [2:0] m_axi_mem_ARID,\n",
            "    /* output [4:0] m_axi_mem_ARLOCK; */\n",
            "    output m_axi_mem_ARLOCK,\n",
            "    input [7:0] s_axis_a_TDATA, s_axis_a_TVALID\n",
            "); endmodule"
        )
        .to_owned()];
        let dut = Dut::find(verilog, "Top");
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
    }

    /// Exercise the shared offset policy through the packaged RTL scanner.
    #[test]
    fn direct_offset_probe_order_follows_naming_fixture() {
        let fixture = include_str!("../../../../tapa-core/tapa-ir/testdata/naming_conventions.tsv");
        let mut checked = 0;
        for line in fixture
            .lines()
            .filter(|line| line.starts_with("direct_offset_port\t"))
        {
            let fields: Vec<&str> = line.split('\t').collect();
            let (base, candidates) = (fields[1], &fields[2..]);
            assert!(candidates.len() >= 2, "probe list needs candidates: {line}");
            // RTL declaring exactly one candidate binds that port.
            for expected in candidates {
                let rtl = vec![format!(
                    "module m({expected});\ninput [63:0] {expected};\nendmodule"
                )];
                assert_eq!(unclaimed_offset(rtl, base), *expected, "line: {line}");
            }
            // All candidates declared resolves in fixture probe order;
            // none declared falls back to the first spelling.
            let declarations = candidates
                .iter()
                .map(|candidate| format!("input [63:0] {candidate};"))
                .collect::<Vec<_>>()
                .join("\n");
            let rtl = vec![format!("module m();\n{declarations}\nendmodule")];
            assert_eq!(unclaimed_offset(rtl, base), candidates[0], "line: {line}");
            assert_eq!(
                unclaimed_offset(Vec::new(), base),
                candidates[0],
                "line: {line}"
            );
            checked += 1;
        }
        assert!(
            checked >= 1,
            "fixture lost its direct_offset_port production"
        );
    }
}
