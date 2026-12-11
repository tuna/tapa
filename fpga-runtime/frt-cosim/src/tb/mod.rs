pub(crate) mod names;
pub mod verilator;
pub mod xsim;

use std::collections::HashMap;

use crate::error::{CosimError, Result};
use crate::metadata::{normalized_scalar_bytes, register_offset, ArgKind, KernelSpec, Mode};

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
fn required_register_offset(spec: &KernelSpec, name: &str) -> Result<u32> {
    match register_offset(&spec.scalar_register_map, name) {
        Some(offset) => Ok(offset),
        None if spec.mode == Mode::Hls => Ok(0),
        None => Err(CosimError::Metadata(format!(
            "no control register offset for arg {name:?}: the s_axi control register map is \
             missing or incomplete (the map is read from packaged Verilog named \
             *_control_s_axi.v or s_axi_control.v)"
        ))),
    }
}

pub(crate) fn read_verilog_contents(spec: &KernelSpec) -> Vec<String> {
    spec.verilog_files
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .collect()
}

/// Mask comments and quoted strings before lexical declaration probes.
pub(super) fn verilog_code(text: &str) -> std::borrow::Cow<'_, str> {
    static NON_CODE: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r#"(?s)"(?:\\.|[^"\\])*"|//[^\r\n]*|/\*.*?\*/"#).unwrap()
    });
    NON_CODE.replace_all(text, |token: &regex_lite::Captures<'_>| {
        token[0]
            .bytes()
            .map(|byte| match byte {
                b'\r' | b'\n' => char::from(byte),
                _ => ' ',
            })
            .collect::<String>()
    })
}

/// Direct-offset scalar port on the DUT module.
///
/// Vitis HLS through 2024.2 emits `<name>_offset` for `offset=direct`
/// `m_axi` arguments; 2025.1+ renamed the generated scalar to
/// `<name>_r`. Prefer the conventional spelling and fall back to the
/// 2025 one only when the RTL declares it exclusively, so the
/// testbench pins whatever port the packaged module actually has.
pub(crate) fn direct_offset_port_name(verilog_contents: &[String], name: &str) -> String {
    let conventional = format!("{name}_offset");
    if port_declaration(verilog_contents, &conventional).is_some() {
        return conventional;
    }
    let vitis_2025 = format!("{name}_r");
    if port_declaration(verilog_contents, &vitis_2025).is_some() {
        return vitis_2025;
    }
    // Neither spelling is declared (encrypted IP cannot be scanned): pin the
    // conventional one and say so, or elaboration fails far from the cause.
    eprintln!(
        "frt-cosim: neither {conventional:?} nor {vitis_2025:?} was found in the \
         packaged RTL; pinning {conventional:?}"
    );
    conventional
}

/// The packed width of a port's declaration in the packaged Verilog
/// (`[N:0]` → N+1, absent → 1), or `None` when undeclared.
///
/// This is the one declaration probe for the testbenches.
pub(crate) fn port_declaration(verilog_contents: &[String], port: &str) -> Option<usize> {
    static WIDTH_RE: std::sync::LazyLock<regex_lite::Regex> =
        std::sync::LazyLock::new(|| regex_lite::Regex::new(r"\[\s*(\d+)\s*:\s*0\s*\]").unwrap());
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    for text in verilog_contents {
        let code = verilog_code(text);
        // Verilog declarations end at `;` and may span lines or carry
        // several declarators (`output [2:0] a, output b`): the width comes
        // from the port's own direction segment, so `[2:0] a` cannot lend
        // its dimension to the scalar `b`.
        for decl in code.split(';') {
            for (name_pos, _) in decl.match_indices(port) {
                if decl[..name_pos].chars().next_back().is_some_and(is_word)
                    || decl[name_pos + port.len()..]
                        .chars()
                        .next()
                        .is_some_and(is_word)
                {
                    continue;
                }
                let head = &decl[..name_pos];
                let dir = ["input", "output", "inout"]
                    .iter()
                    .filter_map(|kw| {
                        head.rmatch_indices(kw).find_map(|(p, m)| {
                            let before_ok =
                                head[..p].chars().next_back().is_none_or(|c| !is_word(c));
                            let after_ok = head[p + m.len()..]
                                .chars()
                                .next()
                                .is_none_or(|c| !is_word(c));
                            (before_ok && after_ok).then_some(p + m.len())
                        })
                    })
                    .max();
                let Some(seg_start) = dir else {
                    continue;
                };
                let width = WIDTH_RE
                    .captures_iter(&head[seg_start..])
                    .last()
                    .and_then(|c| c[1].parse::<usize>().ok())
                    .map_or(1, |n| n + 1);
                return Some(width);
            }
        }
    }
    None
}

/// The four groups [`classify_args`] sorts a spec's args into:
/// mmaps, scalars, input streams, output streams.
pub(crate) type ClassifiedArgs = (Vec<MmapArg>, Vec<ScalarArg>, Vec<StreamArg>, Vec<StreamArg>);

#[allow(
    clippy::implicit_hasher,
    reason = "generic hasher adds no value for internal helper"
)]
pub(crate) fn classify_args(
    spec: &KernelSpec,
    scalar_values: &HashMap<u32, Vec<u8>>,
    verilog_contents: &[String],
    base_addresses: &HashMap<String, u64>,
    naming: Naming,
    literal: fn(u32, &[u8]) -> String,
) -> Result<ClassifiedArgs> {
    use crate::metadata::{StreamDir, StreamProtocol};
    use names::{infer_peek_name, stream_peek_ports_exist, top_module_contents};

    let top_file =
        std::cell::LazyCell::new(|| top_module_contents(verilog_contents, &spec.top_name));
    let mut mmaps = vec![];
    let mut scalars = vec![];
    let mut streams_in = vec![];
    let mut streams_out = vec![];

    for arg in &spec.args {
        match &arg.kind {
            ArgKind::Mmap { data_width, .. } => {
                let offset = required_register_offset(spec, &arg.name)?;
                mmaps.push(MmapArg::new(
                    naming,
                    &arg.name,
                    &direct_offset_port_name(verilog_contents, &arg.name),
                    (*data_width as usize).div_ceil(8),
                    base_addresses.get(&arg.name).copied().unwrap_or(0),
                    offset,
                ));
            }
            ArgKind::Scalar { width } => {
                let offset = required_register_offset(spec, &arg.name)?;
                let bytes =
                    normalized_scalar_bytes(*width, scalar_values.get(&arg.id).map(Vec::as_slice));
                scalars.push(ScalarArg::new(
                    naming,
                    &arg.name,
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
                let peek = (spec.mode == Mode::Hls && *dir == StreamDir::In)
                    .then(|| infer_peek_name(&arg.name))
                    .filter(|cand| stream_peek_ports_exist(&top_file, cand));
                let payload_width_bits = if spec.mode == Mode::Hls && !axis {
                    let top_file = *top_file;
                    let suffix = if *dir == StreamDir::In {
                        "_dout"
                    } else {
                        "_din"
                    };
                    let data_port = format!("{}{suffix}", arg.name);
                    // A scalar or unresolved symbolic range is reported as one
                    // bit by the declaration probe; neither describes a positive
                    // payload plus its EoT bit. Host storage width cannot replace
                    // the missing RTL width (u<7> occupies eight host bits).
                    let aggregate_width = port_declaration(top_file, &data_port)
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
                        if port_declaration(top_file, &peek_port) != Some(aggregate_width) {
                            return Err(CosimError::Metadata(format!(
                                "HLS peek port '{peek_port}' must match the {aggregate_width}-bit stream port '{data_port}'"
                            )));
                        }
                    }
                    aggregate_width - 1
                } else {
                    w * 8
                };
                let s = StreamArg::new(naming, &arg.name, w, payload_width_bits, peek, axis);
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

// Each template field is the lower-case spelling of its AXI suffix.
// Derive both together so a field cannot silently bind a different pin.
macro_rules! axi_signals {
    ($($field:ident),+ $(,)?) => {
        pub(crate) struct AxiSignals {
            $(pub $field: String,)+
        }

        impl AxiSignals {
            fn new(name: &str, naming: Naming) -> Self {
                let prefix = format!("{}{name}_", tapa_protocol::M_AXI_PREFIX);
                Self {
                    $($field: naming.signal(&prefix, &stringify!($field).to_ascii_uppercase()),)+
                }
            }
        }
    };
}

axi_signals! {
    araddr, arburst, arcache, arid, arlen, arlock, arprot, arqos, arready, arsize, arvalid,
    awaddr, awburst, awcache, awid, awlen, awlock, awprot, awqos, awready, awsize, awvalid,
    bid, bready, bresp, bvalid,
    rdata, rid, rlast, rready, rresp, rvalid,
    wdata, wlast, wready, wstrb, wvalid,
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
    pub axi: AxiSignals,
    pub data_width_bytes: usize,
    pub base_addr: u64,
    pub reg_offset_lo: u32,
    pub reg_offset_hi: u32,
    /// ARID width the packaged RTL declares. Only xsim declares the AXI
    /// signals itself and so needs it; Verilator leaves it zero.
    pub id_width: usize,
    /// ARLOCK/AWLOCK width the packaged RTL declares. AXI4 uses one bit while
    /// older AXI3 modules use two; only xsim needs to mirror it.
    pub lock_width: usize,
}

impl MmapArg {
    fn new(
        naming: Naming,
        name: &str,
        offset_port: &str,
        data_width_bytes: usize,
        base_addr: u64,
        reg_offset_lo: u32,
    ) -> Self {
        Self {
            name: name.to_owned(),
            ident: (naming.ident)(name),
            offset_port: (naming.port)(offset_port),
            axi: AxiSignals::new(name, naming),
            data_width_bytes,
            base_addr,
            reg_offset_lo,
            reg_offset_hi: reg_offset_lo + 4,
            id_width: 0,
            lock_width: 0,
        }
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
        width_bytes: usize,
        payload_width_bits: usize,
        peek: Option<String>,
        axis: bool,
    ) -> Self {
        let peek_name = peek.unwrap_or_default();
        Self {
            name: name.to_owned(),
            ident: (naming.ident)(name),
            sig: StreamSignals::new(name, &peek_name, naming),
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
    use super::{classify_args, port_declaration, KernelSpec, Mode};
    use super::{direct_offset_port_name, register_offset};
    use crate::metadata::{ArgKind, ArgSpec};
    use std::collections::HashMap;

    fn scalar_spec(mode: Mode, register_map: HashMap<String, u32>) -> KernelSpec {
        KernelSpec {
            top_name: "Top".to_owned(),
            mode,
            args: vec![ArgSpec {
                name: "n".to_owned(),
                id: 0,
                kind: ArgKind::Scalar { width: 32 },
            }],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: register_map,
            inlined: Vec::new(),
            memories: Vec::new(),
            rings: Vec::new(),
        }
    }

    fn classify_offsets(spec: &KernelSpec) -> crate::error::Result<Vec<u32>> {
        let naming = super::Naming {
            ident: str::to_owned,
            port: str::to_owned,
        };
        let (_, scalars, _, _) = classify_args(
            spec,
            &HashMap::new(),
            &[],
            &HashMap::new(),
            naming,
            |_, _| String::new(),
        )?;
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
        let spec = scalar_spec(
            Mode::Vitis,
            HashMap::from([("L3_OUT_DIST".to_owned(), 0x1c_u32)]),
        );
        assert_eq!(
            register_offset(&spec.scalar_register_map, "l3_out_dist"),
            Some(0x1c)
        );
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
    fn direct_offset_prefers_conventional_spelling() {
        let rtl = vec!["module m(mmap_offset);\ninput [63:0] mmap_offset;\nendmodule".to_owned()];
        assert_eq!(direct_offset_port_name(&rtl, "mmap"), "mmap_offset");
    }

    #[test]
    fn direct_offset_falls_back_to_vitis_2025_spelling() {
        let rtl = vec!["module m(mmap_r);\ninput [63:0] mmap_r;\nendmodule".to_owned()];
        assert_eq!(direct_offset_port_name(&rtl, "mmap"), "mmap_r");
    }

    #[test]
    fn direct_offset_defaults_to_conventional_when_neither_declared() {
        let rtl = vec!["module m(ap_clk);\ninput ap_clk;\nendmodule".to_owned()];
        assert_eq!(direct_offset_port_name(&rtl, "mmap"), "mmap_offset");
    }

    #[test]
    fn direct_offset_ignores_non_declaration_mentions() {
        // `mmap_offset` appearing only in a comment must not mask the
        // actually-declared 2025-style port.
        let rtl = vec![
            "// carries mmap_offset semantics\nmodule m(mmap_r);\ninput [63:0] mmap_r;\nendmodule"
                .to_owned(),
        ];
        assert_eq!(direct_offset_port_name(&rtl, "mmap"), "mmap_r");
    }

    /// The probe order is shared with `tapa-codegen`'s child-instance
    /// pinning through the cross-tool naming fixture; both tests read
    /// the same file, so the two implementations cannot drift apart.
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
        assert_eq!(port_declaration(&verilog, "m_axi_mem_ARID"), Some(3));
        // The scalar declarator must not inherit the sibling's [2:0].
        assert_eq!(port_declaration(&verilog, "m_axi_mem_ARLOCK"), Some(1));
        // A shared dimension covers every name in its own segment.
        assert_eq!(port_declaration(&verilog, "s_axis_a_TDATA"), Some(8));
        assert_eq!(port_declaration(&verilog, "s_axis_a_TVALID"), Some(8));
        assert_eq!(port_declaration(&verilog, "no_such_port"), None);
        assert_eq!(
            port_declaration(&verilog, "comment_only"),
            None,
            "commented declarations must not create ports"
        );
        // A name that is only a prefix of another port is not a match.
        assert_eq!(port_declaration(&verilog, "m_axi_mem_ARI"), None);
    }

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
                assert_eq!(
                    direct_offset_port_name(&rtl, base),
                    *expected,
                    "line: {line}"
                );
            }
            // All candidates declared resolves in fixture probe order;
            // none declared falls back to the first spelling.
            let declarations = candidates
                .iter()
                .map(|candidate| format!("input [63:0] {candidate};"))
                .collect::<Vec<_>>()
                .join("\n");
            let rtl = vec![format!("module m();\n{declarations}\nendmodule")];
            assert_eq!(
                direct_offset_port_name(&rtl, base),
                candidates[0],
                "line: {line}"
            );
            assert_eq!(
                direct_offset_port_name(&[], base),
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
