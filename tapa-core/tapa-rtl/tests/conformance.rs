//! Round trips of actual HLS interfaces through the public RTL API.

use tapa_rtl::builder::{Expr, ModuleInstance, PortArg};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::param::Parameter;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::{Signal, SignalKind};
use tapa_rtl::{ParseError, VerilogModule};

const LEAF: &str = include_str!("../../testdata/rtl/LowerLevelTask.v");
const UPPER: &str = include_str!("../../testdata/rtl/UpperLevelTask.v");

fn mutable(source: &str) -> MutableModule {
    MutableModule::from_parsed(VerilogModule::parse(source).unwrap())
}

fn round_trip(module: &MutableModule) -> VerilogModule {
    let rtl = module.emit().unwrap();
    let parsed = VerilogModule::parse(&rtl).unwrap_or_else(|e| panic!("{e}\n{rtl}"));
    assert_eq!(parsed.name, module.inner.name, "module name after emission");
    assert_eq!(
        parsed.ports, module.inner.ports,
        "ordered port declarations in {rtl}"
    );
    assert_eq!(
        parsed.parameters, module.inner.parameters,
        "parameter defaults in {rtl}"
    );
    parsed
}

#[test]
fn hls_headers_preserve_handshakes_streams_and_state_parameters() {
    for (source, name, states) in [(LEAF, "LowerLevelTask", 1), (UPPER, "UpperLevelTask", 2)] {
        let module = mutable(source);
        let m = &module.inner;
        assert_eq!(m.source(), source);
        assert_eq!(m.name, name);
        assert_eq!(m.ports.len(), 17);
        assert_eq!(m.parameters.len(), states);
        for (i, param) in m.parameters.iter().enumerate() {
            assert_eq!(param.name, format!("ap_ST_fsm_state{}", i + 1));
            assert_eq!(param.default.as_str(), format!("{states}'d{}", i + 1));
        }

        let port = |name| m.find_port(name).unwrap();
        assert_eq!(port("ap_clk").direction, Direction::Input);
        assert_eq!(port("ap_done").direction, Direction::Output);
        assert!(m.signals.len() >= 2);
        assert_eq!(
            m.signals.iter().find(|s| s.name == "ap_done").unwrap().kind,
            SignalKind::Reg
        );
        let input = port("istream_s_dout");
        assert_eq!(input.direction, Direction::Input);
        let width = input.width.as_ref().unwrap();
        assert_eq!(width.as_str(), "[64:0]");
        assert_eq!(port("ostreams_s_din").direction, Direction::Output);
        assert_eq!(port("ostreams_s_din").width, input.width);
        assert!(!module.body_text.is_empty());
        let emitted = round_trip(&module);
        assert!(emitted.source().contains("endmodule"));
    }
}

#[test]
fn leaf_edits_survive_emission_with_and_without_hls_cleanup() {
    for cleanup in [false, true] {
        let mut module = mutable(LEAF);
        if cleanup {
            module.cleanup_hls_artifacts();
            assert!(module.inner.parameters.is_empty());
            for signal in &module.inner.signals {
                assert!(
                    !signal.name.contains("_blk") && !signal.name.starts_with("ap_CS_fsm"),
                    "{signal}"
                );
            }
            for stale in ["ap_ST_fsm_state1_blk", "always", "initial begin"] {
                assert!(!module.body_text.contains(stale), "{stale}");
            }
            assert!(module
                .body_text
                .contains("assign istream_peek_read = 1'b0;"));
        }
        let mut pins = module.declarations();
        pins.add_port(Port::new("new_port", Direction::Output, None))
            .unwrap();
        pins.add_signal(Signal::new("new_wire", SignalKind::Wire, None))
            .unwrap();
        pins.add_instance(
            ModuleInstance::new("sub_mod", "sub_inst")
                .with_ports(vec![PortArg::signal("clk", "ap_clk")]),
        );
        pins.drive("new_wire", Expr::ident("ap_clk"));
        let edited = round_trip(&module);
        assert!(edited.find_port("new_port").is_some());
        assert!(edited.signals.iter().any(|s| s.name == "new_wire"));
        for text in [
            "wire new_wire;",
            "sub_mod sub_inst",
            "assign new_wire = ap_clk;",
        ] {
            assert_eq!(edited.source().matches(text).count(), 1, "{text}");
        }
    }
}

#[test]
fn remove_port_excludes_it_from_the_emitted_interface() {
    let mut module = mutable(LEAF);
    module.remove_port("ostreams_peek");
    assert!(round_trip(&module).find_port("ostreams_peek").is_none());
}

#[test]
fn grouped_parameters_keep_their_type_and_only_prove_unchanged_values() {
    let module = round_trip(&mutable(
        "module M #(parameter signed [3:0] A=7, B=8, parameter [3:0] C=17,
                   parameter [A-1:0] D=(4+4)*8, parameter E=2*D,
                   parameter [3:0] W=15, K=3, parameter signed HI=W*K-1,
                   parameter [7:0] X=15, Y=3, parameter XY=X*Y)
         (input [A-1:0] a, input [B-1:0] b, input [C-1:0] c, input [E-1:0] e,
          input [HI:0] wide, input [XY-1:0] product, input [$clog2(W*K/K)+0:0] wrapped); endmodule",
    ));
    assert_eq!(module.parameters[1].data_type.as_str(), "signed[3:0]");
    let widths = tapa_rtl::port::Widths::new(&module.parameters);
    let bits = |name| widths.bits(module.find_port(name).unwrap());
    assert_eq!(bits("a"), Some(7));
    assert_eq!(bits("b"), None); // -8
    assert_eq!(bits("c"), None); // 1
    assert_eq!(bits("e"), Some(128));
    assert_eq!(bits("wide"), Some(45)); // The unsized 1 widens the product.
    assert_eq!(bits("product"), Some(45)); // Same operands stored in wider parameters.
    assert_eq!(bits("wrapped"), None); // The product inside $clog2 can wrap before division.
}

#[test]
fn packed_ranges_follow_the_declared_type_through_rewrites() {
    let module = VerilogModule::parse(
        "module M #(parameter N=64) (
         input logic [1:0][N-1:0] i,
         output [0:1][N-1:0] o,
         input int count, input struct packed { logic [7:0] tag; } meta);
         wire guard = $bits(logic [7:0]) == 8;
         assign o = guard ? i : 0;
         endmodule",
    )
    .unwrap();
    for source in [
        module
            .with_port_aliases(|pin| Some(format!("phys_{pin}")))
            .unwrap(),
        MutableModule::from_parsed(module.clone()).emit().unwrap(),
        MutableModule::from_interface(module).emit().unwrap(),
    ] {
        let parsed = VerilogModule::parse(&source).unwrap();
        assert_eq!(parsed.ports.len(), 4);
        let widths = tapa_rtl::port::Widths::new(&parsed.parameters);
        for (port, shape) in parsed.ports.iter().zip(["[1:0][N-1:0]", "[0:1][N-1:0]"]) {
            assert_eq!(port.width.as_ref().unwrap().as_str(), shape);
            let bits = widths.bits(port);
            assert_eq!(bits, Some(128), "{source}");
        }
        assert_eq!(parsed.ports[2].width.as_ref().unwrap().as_str(), "int");
        assert!(
            parsed.ports[2..].iter().all(|p| p.bit_width().is_none()),
            "{source}"
        );
        let guard = parsed.signals.iter().find(|s| s.name == "guard").unwrap();
        assert!(guard.width.is_none(), "{source}");
    }
}

/// Vivado rejects a width parameter declared after a port that uses it.
#[test]
fn upper_header_declares_parameters_before_their_uses() {
    let mut module = mutable(UPPER);
    let name = "C_S_AXI_CONTROL_ADDR_WIDTH";
    module.inner.parameters.push(Parameter {
        name: name.into(),
        default: "6".into(),
        data_type: "".into(),
    });
    let addr = "s_axi_control_AWADDR";
    let mut pins = module.declarations();
    pins.add_port(Port::new(
        addr,
        Direction::Input,
        Some(Width::new(&format!("{name}-1"), "0")),
    ))
    .unwrap();
    pins.add_port(Port::new("extra_out", Direction::Output, None))
        .unwrap();
    let edited = round_trip(&module);
    let rtl = edited.source();
    let header = rtl.find("module UpperLevelTask").unwrap();
    let params = rtl.find("#(").unwrap();
    let declaration = rtl.find(&format!("parameter {name}")).unwrap();
    let port = rtl.find(addr).unwrap();
    assert!(
        header < params && params < declaration && declaration < port,
        "{rtl}"
    );
    assert_eq!(
        tapa_rtl::port::Widths::new(&edited.parameters).bits(edited.find_port(addr).unwrap()),
        Some(6)
    );
}

#[test]
fn malformed_interfaces_locate_the_module_and_bad_declaration() {
    let empty = VerilogModule::parse("").unwrap_err();
    assert!(matches!(empty, ParseError::EmptyInput) && empty.to_string().contains("empty"));
    let missing = VerilogModule::parse("this is not verilog code").unwrap_err();
    assert!(matches!(missing, ParseError::NoModuleFound) && !missing.to_string().is_empty());

    for (rtl, module, problem) in [
        (
            "module Broken (a);\ninput [31:0 a\nendmodule\n",
            "Broken",
            "malformed port",
        ),
        (
            "module BadParam (a);\nparameter = ;\ninput a;\nendmodule\n",
            "BadParam",
            "malformed parameter",
        ),
        (
            "module Missing (a, b);\ninput a;\nendmodule\n",
            "Missing",
            "port `b`",
        ),
        ("module Broken (a\n", "Broken", "module header"),
    ] {
        let error = VerilogModule::parse(rtl).unwrap_err().to_string();
        assert!(error.contains(module) && error.contains(problem), "{error}");
    }
}
