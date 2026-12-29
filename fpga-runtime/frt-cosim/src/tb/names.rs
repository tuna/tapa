use super::Backend;
use std::borrow::Cow;
use tapa_ir::port::is_ascii_identifier;

impl Backend<'_> {
    /// Render the host's UTF-8 lookup key independently of the physical pin.
    /// `XSim` sign-extends high bytes in string literals, even with escapes.
    /// In C++ a three-digit octal escape ends before any following digit.
    pub(super) fn dpi_port(self, name: &str) -> impl std::fmt::Display + '_ {
        let xsim = matches!(self, Self::Xsim);
        std::fmt::from_fn(move |f| {
            if name
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
            {
                return write!(f, r#""{name}""#);
            }
            if xsim {
                write!(f, "string'({}'h", name.len() * 8)?;
                for byte in name.bytes() {
                    write!(f, "{byte:02x}")?;
                }
                f.write_str(")")
            } else {
                f.write_str("\"")?;
                for byte in name.bytes() {
                    write!(f, "\\{byte:03o}")?;
                }
                f.write_str("\"")
            }
        })
    }

    /// Testbench state needs a bare identifier, even for escaped Verilog pins.
    pub(super) fn ident<'n>(self, name: impl Into<Cow<'n, str>>) -> Cow<'n, str> {
        use std::fmt::Write;
        let name = name.into();
        if is_ascii_identifier(&name) {
            return name;
        }
        let mut out = String::with_capacity(name.len());
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                out.push(ch);
            } else if matches!(self, Self::Xsim) {
                let _ = write!(out, "__{:03x}", ch as u32);
            } else if ch != ']' {
                out.push('_');
            }
        }
        if out.as_bytes().first().is_none_or(u8::is_ascii_digit) {
            out.insert(0, '_');
        }
        Cow::Owned(out)
    }

    pub(super) fn port<'n>(self, name: impl Into<Cow<'n, str>>) -> Cow<'n, str> {
        let name = name.into();
        match self {
            Self::Verilator(pins) => pins
                .renamed
                .get(name.as_ref())
                .map_or_else(|| self.ident(name), |pin| Cow::Owned((*pin).to_owned())),
            Self::Xsim if is_ascii_identifier(&name) => name,
            Self::Xsim => Cow::Owned(format!("\\{name} ")),
        }
    }

    // A Verilator header can escape a whole bus uniformly, or rename
    // individual members. Paste only a prefix shared by every used pin.
    pub(super) fn axi_prefix<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        let pins = match self {
            Self::Verilator(pins) if !pins.renamed.is_empty() => &pins.renamed,
            Self::Xsim | Self::Verilator(..) => return is_ascii_identifier(name).then_some(name),
        };
        let mut member = name.to_owned();
        let mut prefix = None;
        for pin in super::axi_signals() {
            member.truncate(name.len());
            member.push_str(pin.suffix);
            let stem = match pins.get(&member) {
                Some(actual) => actual.strip_suffix(pin.suffix)?,
                None => name,
            };
            if prefix.replace(stem).is_some_and(|old| old != stem) {
                return None;
            }
        }
        prefix.filter(|stem| is_ascii_identifier(stem))
    }

    pub(super) fn signal(self, name: &str, suffix: &str) -> String {
        self.port([name, suffix].concat()).into_owned()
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
        assert_eq!(Backend::Xsim.port("plain_name"), "plain_name");
        assert_eq!(Backend::Xsim.port("chan[0]"), "\\chan[0] ");
        assert_eq!(Backend::Xsim.port("a.b"), "\\a.b ");
        assert_eq!(Backend::Xsim.port("foo-bar"), "\\foo-bar ");
    }

    #[test]
    fn xsim_keeps_internal_identifiers_bare() {
        assert_eq!(Backend::Xsim.ident("plain_name"), "plain_name");
        assert_eq!(Backend::Xsim.ident("chan[0]"), "chan__05b0__05d");
        assert_eq!(Backend::Xsim.ident("a.b"), "a__02eb");
        assert_eq!(Backend::Xsim.ident("foo-bar"), "foo__02dbar");
    }

    #[test]
    fn conventional_cpp_spelling_without_a_verilated_header() {
        let members = crate::tb::verilator::Header::default();
        let backend = Backend::Verilator(&members);
        assert_eq!(backend.ident("plain_name"), "plain_name");
        assert_eq!(backend.ident("chan[0]"), "chan_0");
        assert_eq!(backend.ident("a.b"), "a_b");
        assert_eq!(backend.ident("foo-bar"), "foo_bar");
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
