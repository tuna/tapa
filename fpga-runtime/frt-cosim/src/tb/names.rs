pub fn escape_verilog_identifier(name: &str) -> String {
    if is_bare_verilog_identifier(name) {
        return name.to_owned();
    }
    format!("\\{name} ")
}

pub fn verilator_identifier(name: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            let _ = write!(out, "__{:03x}", ch as u32);
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

pub fn cpp_identifier(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else if ch == ']' {
            // skip closing bracket
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

pub fn infer_peek_name(stream_name: &str) -> String {
    if let Some(base) = stream_name.strip_suffix("_s") {
        return format!("{base}_peek");
    }
    if let Some((base, suffix)) = stream_name.rsplit_once('_') {
        if suffix.chars().all(|c| c.is_ascii_digit()) {
            return format!("{base}_peek_{suffix}");
        }
    }
    format!("{stream_name}_peek")
}

fn is_bare_verilog_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_verilog_identifiers_using_backslash_syntax() {
        assert_eq!(escape_verilog_identifier("plain_name"), "plain_name");
        assert_eq!(escape_verilog_identifier("chan[0]"), "\\chan[0] ");
        assert_eq!(escape_verilog_identifier("a.b"), "\\a.b ");
        assert_eq!(escape_verilog_identifier("foo-bar"), "\\foo-bar ");
    }

    #[test]
    fn mangles_identifiers_like_verilator() {
        assert_eq!(verilator_identifier("plain_name"), "plain_name");
        assert_eq!(verilator_identifier("chan[0]"), "chan__05b0__05d");
        assert_eq!(verilator_identifier("a.b"), "a__02eb");
        assert_eq!(verilator_identifier("foo-bar"), "foo__02dbar");
    }

    #[test]
    fn creates_cpp_safe_identifiers_like_the_verilator_headers() {
        assert_eq!(cpp_identifier("plain_name"), "plain_name");
        assert_eq!(cpp_identifier("chan[0]"), "chan_0");
        assert_eq!(cpp_identifier("a.b"), "a_b");
        assert_eq!(cpp_identifier("foo-bar"), "foo_bar");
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
    }

    #[test]
    fn stream_probes_inspect_only_the_named_dut() {
        for module_name in ["Top", "\\Top"] {
            let rtl = vec![
                "module \\Top#Child (input [31:0] stream_dout, stream_peek_dout, input stream_peek_empty_n); endmodule".to_owned(),
                "module TopChild (input [31:0] stream_dout, stream_peek_dout, input stream_peek_empty_n); endmodule".to_owned(),
                format!("module Shadow(input [63:0] mem_offset); endmodule module {module_name} (input [7:0] stream_dout, input [63:0] mem_r); endmodule"),
            ];
            let dut = crate::tb::Dut::find(rtl, "Top", crate::tb::Dut::parse);
            assert_eq!(
                dut.direct_offset("mem", &tapa_protocol::HlsPins::default())
                    .unwrap(),
                "mem_r"
            );
            assert_eq!(
                dut.width("stream_dout"),
                Some(8),
                "DUT {module_name} must supply its own stream width"
            );
            assert!(
                dut.peek("stream_peek", &tapa_protocol::HlsPins::default())
                    .is_none(),
                "DUT {module_name} must not inherit another module's peek ports"
            );
        }
    }
}
