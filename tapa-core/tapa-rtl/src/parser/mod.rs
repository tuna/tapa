//! Verilog module parser for TAPA-generated module headers.
//!
//! All structure comes from a single `tree-sitter-systemverilog` parse
//! (headers, ports, parameters, signal declarations).

mod inspection;
mod tree_sitter;

pub use inspection::{clean_hls_body, is_hls_signal};
pub use tree_sitter::{is_literal_token, parse_module, requires_instance_escape, Selection};

#[cfg(test)]
mod tests {
    use crate::port::Direction;
    use crate::signal::SignalKind;
    use crate::{ParseError, VerilogModule};

    fn port<'m>(m: &'m VerilogModule, name: &str) -> &'m crate::port::Port {
        m.find_port(name).unwrap_or_else(|| panic!("port {name}"))
    }

    fn signal_names(m: &VerilogModule) -> Vec<&str> {
        m.signals.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn parse_simple_module() {
        let src = "\
// Leading comment
module Simple (
  ap_clk,
  data_out
);

input ap_clk;   // trailing comment
output [31:0] data_out;

wire [31:0] internal;
reg done;

endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(m.name, "Simple");
        assert_eq!(m.ports.len(), 2, "ports");
        assert!(m.parameters.is_empty(), "no params");
        assert!(port(&m, "ap_clk").width.is_none());
        assert!(port(&m, "data_out").width.is_some());
        assert_eq!(port(&m, "data_out").direction, Direction::Output);
        assert_eq!(
            m.signals.iter().map(|s| s.kind).collect::<Vec<_>>(),
            [SignalKind::Wire, SignalKind::Reg]
        );
    }

    #[test]
    fn parse_signal_declaration_forms() {
        // Multiple declarators share the declared width; `signed` and
        // parameter-driven widths are accepted; unpacked dimensions and
        // initializers do not create extra signals.
        let src = "\
module SigForms;
parameter W = 32;
wire [W-1:0] a, b, c;
reg signed [2*(W+1)-1:0] s;
reg [3:0] mem [0:255];
wire [7:0] init = {1'b1, 2'b10};
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(signal_names(&m), ["a", "b", "c", "s", "mem", "init"]);
        assert!(m.signals.iter().all(|s| s.width.is_some()), "all widths");
    }

    #[test]
    fn only_wire_and_reg_are_signals() {
        let src = "\
module NotSignals;
logic l;
integer i;
tri t;
registry_t state;
wired_t bus;
reg actual;
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(signal_names(&m), ["actual"]);
    }

    #[test]
    fn module_scoping_excludes_nested_and_procedural_decls() {
        let src = "\
module Outer #(W = 1) ();
wire own;
module Inner(p);
input p;
parameter INNER = 2;
wire inner;
endmodule
reg top;
always @(posedge clk) begin : blk
  reg local_r;
  top <= 1'b0;
end
generate
if (1) begin : g
  parameter LOCAL = 3;
  wire gen_w;
end
endgenerate
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(signal_names(&m), ["own", "top"]);
        assert!(m.ports.is_empty());
        assert_eq!(m.parameters.len(), 1);
        assert_eq!(m.parameters[0].name, "W");
        let missing = "module Outer(p); module Inner(p); input p; endmodule endmodule";
        let error = VerilogModule::parse(missing).unwrap_err().to_string();
        assert!(
            error.contains("port `p` listed in header but has no declaration"),
            "{error}"
        );
    }

    #[test]
    fn err_on_malformed_signal() {
        let err = VerilogModule::parse("module M;\nwire [31:0] ;\nendmodule\n").unwrap_err();
        assert!(err.to_string().contains("malformed signal"), "err: {err}");
        let err = VerilogModule::parse("module M;\nreg [3:0] a, ;\nendmodule\n").unwrap_err();
        assert!(err.to_string().contains('M'), "err: {err}");
    }

    #[test]
    fn header_errors_name_the_module() {
        for (src, name) in [
            ("module NoHeader(.*);\nendmodule\n", "NoHeader"),
            ("module Unclosed (input a\n", "Unclosed"),
        ] {
            let err = VerilogModule::parse(src).unwrap_err();
            assert!(
                matches!(&err, ParseError::ParseFailed { module, .. } if module == name),
                "err: {err:?}"
            );
        }
    }

    #[test]
    fn parse_parameters_body_and_header_block() {
        let src = "\
module WithParams #(
  parameter WIDTH = 32,
  parameter DEPTH = (1 + (2))
) (
  ap_clk
);
parameter ap_ST_fsm_state1 = 1'd1;
parameter [31:0] DATA_WIDTH = 32;
input ap_clk;
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        let names: Vec<&str> = m.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["WIDTH", "DEPTH", "ap_ST_fsm_state1", "DATA_WIDTH"]);
        assert_eq!(m.parameters[3].data_type.as_str(), "[31:0]");
        assert_eq!(m.parameters[2].data_type.as_str(), "");
    }

    #[test]
    fn empty_and_non_verilog_rejected() {
        VerilogModule::parse("").unwrap_err();
        VerilogModule::parse("   ").unwrap_err();
        VerilogModule::parse("hello world this is not verilog").unwrap_err();
        VerilogModule::parse("logic stray;\nmodule M;\nendmodule\n").unwrap_err();
    }

    #[test]
    fn alias_preserves_separate_port_storage_and_inherited_sign() {
        let rtl = VerilogModule::parse(
            "module M(i,q,r,v,h,p,a); input signed [7:0] i; wire [7:0] i;
             (* keep = 1 *) reg [7:0] q=0, r=1; output signed [7:0] q,r;
             output signed [7:0] v; logic signed [7:0] v; output h; supply1 h;
             output [7:0] p; reg signed [7:0] p; output signed [7:0] a [0:1];
             always @* begin q=i>>>1; r=q>>>1; v=r; end endmodule",
        )
        .unwrap()
        .with_port_aliases(|pin| (pin != "r").then(|| format!("phys_{pin}")))
        .unwrap();
        assert!(rtl.contains("wire signed [7:0] i;"), "{rtl}");
        assert!(
            rtl.contains("(* keep = 1 *) reg signed [7:0] q=0, r=1;"),
            "{rtl}"
        );
        assert!(rtl.contains("logic signed [7:0] v;"), "{rtl}");
        assert_eq!(
            signal_names(&VerilogModule::parse(&rtl).unwrap()),
            ["i", "q", "r", "p", "a"]
        );
        for pin in ["q", "p", "a [0:1]"] {
            assert!(
                rtl.contains(&format!("output wire signed [7:0] phys_{pin};")),
                "{rtl}"
            );
        }
        assert!(rtl.contains("wire signed [7:0] a [0:1];"), "{rtl}");
    }

    #[test]
    fn alias_requires_a_named_enum_type() {
        let module = VerilogModule::parse(
            "module M(input pkg::enum_t q, output enum logic [1:0] {Idle, Busy} a, b); endmodule",
        )
        .unwrap();
        let rename = |pin| module.with_port_aliases(|name| (name == pin).then(|| "p".into()));
        assert!(rename("q").unwrap().contains("pkg::enum_t q;"));
        let message = rename("b").unwrap_err().to_string();
        assert!(
            message.contains("pin `b`") && message.contains("typedef"),
            "{message}"
        );
    }

    #[test]
    fn alias_rejects_ambiguous_storage_signs() {
        for (sign, declaration) in [
            ("signed", "reg [7:0] a, q;"),
            ("signed", "reg unsigned [7:0] q;"),
            (
                "",
                "`ifdef WIDE\nreg signed [7:0] q;\n`else\nreg [7:0] q;\n`endif\n",
            ),
        ] {
            let module = VerilogModule::parse(&format!(
                "module M(q, r); output {sign} [7:0] q; input r;\n{declaration} endmodule"
            ))
            .unwrap();
            let rename =
                |pin| module.with_port_aliases(|name| (name == pin).then(|| "physical".into()));
            rename("r").unwrap();
            let error = rename("q").unwrap_err().to_string();
            assert!(error.contains("signed port `q`"), "{error}");
        }
    }

    /// Verilog-2001 declares a body port as a variable with `output reg`;
    /// hand-written custom RTL commonly does, and the ANSI header path
    /// already accepts the same form.
    #[test]
    fn parse_non_ansi_output_reg_ports() {
        let src = "\
module RegPorts (
  a,
  q,
  r
);
input a;
output reg signed [3:0] q;
output reg r;
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(port(&m, "q").direction, Direction::Output);
        assert_eq!(port(&m, "q").bit_width(), Some(4));
        assert_eq!(port(&m, "r").direction, Direction::Output);
        assert_eq!(port(&m, "r").bit_width(), Some(1));
    }

    #[test]
    fn declared_ports_exclude_dimension_and_initializer_references() {
        let source = r"module Body(a, q, r);
parameter N = 4, \seed.bits = 8'hff;
output reg [7:0] q = \seed.bits , r;
input [7:0] a [0:N-1];
endmodule";
        let module = VerilogModule::parse(source).expect("parse non-ANSI declarations");
        let names: Vec<_> = module.ports.iter().map(|port| port.name.as_str()).collect();
        assert_eq!(names, ["a", "q", "r"]);
        assert_eq!(module.parameters[1].name, r"\seed.bits");
        assert_eq!(module.parameters[1].default.as_str(), "8'hff");

        let missing = source.replace("a, q, r", "a, q, r, N");
        let error = VerilogModule::parse(&missing).unwrap_err().to_string();
        assert!(
            error.contains("port `N` listed in header but has no declaration"),
            "{error}"
        );
    }

    #[test]
    fn literal_range_span_must_fit_in_a_port_width() {
        let module = VerilogModule::parse(
            "module Wide(input [4294967295:0] a, output [1:4294967295] b); endmodule",
        )
        .expect("valid literal endpoints");
        assert_eq!(port(&module, "a").bit_width(), None);
        assert_eq!(port(&module, "b").bit_width(), Some(u32::MAX));
    }

    #[test]
    fn parse_ansi_ports() {
        let src = "\
module AnsiMod (
  (* RS_CLK *) input wire [31:0] a,
  output [7:0] b,
  c
);
endmodule
";
        let m = VerilogModule::parse(src).expect("parse");
        assert_eq!(m.name, "AnsiMod");
        assert_eq!(m.ports.len(), 3, "ports");
        assert_eq!(port(&m, "a").direction, Direction::Input);
        assert_eq!(port(&m, "b").direction, Direction::Output);
        // Width is inherited across comma-separated ANSI ports.
        let c = port(&m, "c");
        assert_eq!(c.direction, Direction::Output);
        assert!(c.width.is_some(), "width inherited by c");
    }
}
