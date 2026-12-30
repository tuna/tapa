use super::{ArgSpec, KernelSpec, Mode};
use tapa_ir::port::is_ascii_identifier;

/// Reserve the wrapper and its AXI interface together. A packaged child
/// or custom IP can already use the conventional testbench name.
pub(super) fn testbench(
    spec: &KernelSpec,
    native: bool,
    read_dut: bool,
) -> (String, Option<String>) {
    // Verilator 5.044 mangles adjacent underscores in --top-module.
    let mut top = spec.top_name.as_str();
    if native {
        top = top.trim_start_matches('_');
    }
    let mut name = format!("tb_{top}");
    let mut files = super::sources(spec)
        .filter(|text| text.contains(top))
        .inspect(|text| {
            if text.contains(&name) {
                let names = tapa_protocol::verilog::words(text)
                    .map(|(word, _)| word.trim_start_matches('\\'));
                name = tapa_ir::port::private_prefix_with(&name, 'x', names).into_owned();
            }
        });
    let dut = read_dut.then(|| super::Dut::find(&mut files, &spec.top_name));
    // Other modules can reserve a wrapper name even after the DUT.
    files.for_each(drop);
    (name, dut)
}

/// Render the host's UTF-8 lookup key independently of the physical pin.
/// `XSim` sign-extends high bytes in string literals, even with escapes.
pub(super) fn dpi_port(arg: &ArgSpec) -> impl std::fmt::Display + '_ {
    let name = &arg.name;
    std::fmt::from_fn(move |f| {
        if name
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
        {
            return write!(f, r#""{name}""#);
        }
        write!(f, "string'({}'h", name.len() * 8)?;
        for byte in name.bytes() {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    })
}

pub(super) fn signal<'a>(name: &'a str, suffix: &'a str) -> impl std::fmt::Display + 'a {
    // Every nonempty protocol suffix starts with an underscore.
    let stem = if name.is_empty() { suffix } else { name };
    std::fmt::from_fn(move |f| {
        if is_ascii_identifier(stem) {
            write!(f, "{name}{suffix}")
        } else {
            write!(f, "\\{name}{suffix} ")
        }
    })
}

/// Data, valid, ready, last. HLS writers offer on write, readers on `empty_n`.
pub(super) fn stream_pins(mode: &Mode, writes: bool) -> [&'static str; 4] {
    let [data, status, transfer] = tapa_protocol::stream_ports(writes).map(|pin| pin.suffix);
    match (mode, writes) {
        (Mode::Vitis, _) => tapa_protocol::axis_ports(writes).map(|pin| pin.suffix),
        (Mode::Hls, true) => [data, transfer, status, ""],
        (Mode::Hls, false) => [data, status, transfer, ""],
    }
}

/// The host sees `x_s` for one stream and `x_3` for an array channel.
/// Look up the same physical aliases as the RTL compiler.
pub(super) fn fifo_names(name: &str, peek: bool) -> impl Iterator<Item = String> + '_ {
    let stem = name.strip_suffix("_s").unwrap_or(name);
    let array = tapa_protocol::split_fifo_index(name).map(|(base, index)| (base, index, ""));
    tapa_protocol::fifo_names(stem, array, peek)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_verilog_identifiers_using_backslash_syntax() {
        for (name, suffix, expected) in [
            ("plain_name", "", "plain_name"),
            ("chan[0]", "_TDATA", "\\chan[0]_TDATA "),
            ("a.b", "_dout", "\\a.b_dout "),
            ("foo-bar", "", "\\foo-bar "),
        ] {
            assert_eq!(signal(name, suffix).to_string(), expected);
        }
    }

    fn infer_peek_name(name: &str) -> String {
        fifo_names(name, true).next().unwrap()
    }

    #[test]
    fn infer_peek_name_handles_plain_stream_names() {
        assert_eq!(infer_peek_name("i_next"), "i_next_peek");
        assert_eq!(infer_peek_name("a"), "a_peek");
    }

    #[test]
    fn infer_peek_name_preserves_special_suffix_forms() {
        assert_eq!(infer_peek_name("stream_s"), "stream_peek");
        assert_eq!(infer_peek_name("stream_3"), "stream_peek_3");
        assert_eq!(infer_peek_name("s_"), "s_peek_");
    }

    #[test]
    fn stream_probes_inspect_only_the_named_dut() {
        for module_name in ["Top", "\\Top"] {
            let rtl = vec![
                "module \\Top#Child (input [31:0] stream_dout, stream_peek_dout, input stream_peek_empty_n); endmodule".to_owned(),
                "module TopChild (input [31:0] stream_dout, stream_peek_dout, input stream_peek_empty_n); endmodule".to_owned(),
                format!("module Shadow(input [63:0] mem_offset); endmodule module {module_name} (input [7:0] stream_dout, input [63:0] mem_r); endmodule"),
            ];
            let top = crate::tb::Dut::find(rtl, "Top");
            let dut = crate::tb::Dut::parse(&top);
            let pins = tapa_protocol::HlsPins::default();
            assert_eq!(dut.direct_offset("mem", &pins).unwrap(), "mem_r");
            assert_eq!(
                dut.width("stream_dout"),
                Some(8),
                "DUT {module_name} must supply its own stream width"
            );
            let fifos = tapa_ir::port::HlsFifos::new();
            let reserved = std::collections::HashSet::new();
            let groups = dut.fifo_groups(&pins, &fifos, &reserved);
            let arg = crate::fixtures::stream32(0, "stream", crate::metadata::StreamDir::In, 16);
            assert!(
                groups(&arg, false, Some("stream")).is_none(),
                "DUT {module_name} must not inherit another module's peek ports"
            );
        }
    }
}
