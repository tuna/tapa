// In-src unit tests for child `ModuleInstance` assembly.

use super::*;
use tapa_ir::port::ArgCategory::{AsyncMmap, Istream, Mmap, Ostream, Scalar};
use tapa_rtl::VerilogModule;

/// Assemble one child from the same graph bindings and HLS declarations
/// that determine its wiring. With no parent RTL the streams use local FIFOs.
fn check_instance(
    child_name: &str,
    bindings: &[(&str, ArgCategory, &str)],
    child: Option<&str>,
    parent: Option<&str>,
    required: &[&str],
    forbidden: &[&str],
) {
    let args: BTreeMap<_, _> = bindings
        .iter()
        .map(|&(port, category, source)| (port.to_owned(), Arg::named(source.to_owned(), category)))
        .collect();
    let sig = InstanceSignals::new(&format!("{child_name}_0"), false);
    let parse = |text| VerilogModule::parse(text).unwrap();
    let child_rtl = child.map(parse);
    let parent_rtl = parent.map(parse);
    let mut mmaps = ChildMmaps::new();
    for (port, arg) in args.iter().filter(|(_, arg)| arg.cat.is_mmap_like()) {
        let parent = arg.name().unwrap();
        mmaps.insert(
            port,
            vec![ChildMmap {
                parent,
                interface: child_memory_interface(port, None),
                prefix: m_axi::wire_prefix(parent),
                data_width: 64,
                shared_ids: None,
            }],
        );
    }
    let parent = parent_rtl
        .as_ref()
        .map(|module| ModulePorts::new(module, None, None));
    let ports = child_rtl
        .as_ref()
        .map(|module| ModulePorts::new(module, None, None));
    let text = ChildInstance {
        child_name,
        ports: ports.as_ref(),
        sig: &sig,
        args: &args,
    }
    .build(
        &mut MutableModule::from_interface(
            VerilogModule::parse("module parent(); endmodule").unwrap(),
        ),
        &mmaps,
        |name| {
            parent.as_ref().map_or_else(
                || StreamSource::Fifo(sanitize_array_name(name)),
                StreamSource::Forwarded,
            )
        },
        |_| false,
        (
            Expr::ident(HANDSHAKE_RST_N),
            Expr::ident(tapa_protocol::HANDSHAKE_RST),
        ),
    )
    .unwrap()
    .to_string();
    for pin in required {
        assert!(text.contains(pin), "missing {pin}:\n{text}");
    }
    for pin in forbidden {
        assert!(!text.contains(pin), "unexpected {pin}:\n{text}");
    }
}

#[test]
fn build_child_instance_has_handshake_and_args() {
    check_instance(
        "worker",
        &[("data_in", Istream, "fifo_0"), ("size", Scalar, "n")],
        None,
        None,
        &[
            "worker worker_0",
            ".ap_start(worker_0__ap_start)",
            ".ap_done(worker_0__ap_done)",
            ".size(worker_0__size)",
            "data_in_s_dout",
        ],
        &[],
    );
}

#[test]
fn build_child_instance_uses_hls_stream_names_without_child_rtl() {
    check_instance(
        "worker",
        &[
            ("data_in", Istream, "fifo_0"),
            ("data_out", Ostream, "fifo_1"),
        ],
        None,
        None,
        &[
            ".data_in_s_dout(fifo_0_dout)",
            ".data_out_s_din(fifo_1_din)",
        ],
        &[],
    );
}

#[test]
fn build_child_instance_ties_off_ostream_peek_artifact() {
    check_instance(
        "worker",
        &[("data_out", Ostream, "fifo_1")],
        Some(concat!(
            "module worker(input wire ap_clk, output wire [32:0] data_out_s_din, ",
            "input wire data_out_s_full_n, output wire data_out_s_write, ",
            "input wire [32:0] data_out_peek); endmodule"
        )),
        None,
        &[".data_out_peek('d0)"],
        &[],
    );
}

#[test]
fn build_child_instance_sanitizes_indexed_stream_names() {
    check_instance(
        "worker",
        &[("qs[24]_Network", Istream, "qs[24]_Network")],
        Some(
            "module worker(input wire ap_clk, input wire qs_24_Network_s_dout, \
            input wire qs_24_Network_s_empty_n, output wire qs_24_Network_s_read); endmodule",
        ),
        None,
        &[".qs_24_Network_s_dout(qs_24_Network_dout)"],
        &["qs[24]"],
    );
}

#[test]
fn build_child_instance_connects_istream_peek_inputs() {
    check_instance(
        "switch",
        &[("pkt_in_q0", Istream, "fifo_0")],
        Some(
            "module switch(\n\
             input wire ap_clk,\n\
             input wire pkt_in_q0_dout,\n\
             input wire pkt_in_q0_empty_n,\n\
             output wire pkt_in_q0_read,\n\
             input wire pkt_in_q0_peek_dout,\n\
             input wire pkt_in_q0_peek_empty_n\n\
             ); endmodule",
        ),
        None,
        &[
            ".pkt_in_q0_peek_dout(fifo_0_dout)",
            ".pkt_in_q0_peek_empty_n(fifo_0_empty_n)",
        ],
        &[],
    );
}

#[test]
fn build_child_instance_connects_array_istream_peek_inputs() {
    check_instance(
        "stage",
        &[("in_q[0]", Istream, "fifo[0]")],
        Some(
            "module stage(\n\
             input wire ap_clk,\n\
             input wire in_q_0_dout,\n\
             input wire in_q_0_empty_n,\n\
             output wire in_q_0_read,\n\
             input wire in_q_peek_0_dout,\n\
             input wire in_q_peek_0_empty_n\n\
             ); endmodule",
        ),
        None,
        &[
            ".in_q_peek_0_dout(fifo_0_dout)",
            ".in_q_peek_0_empty_n(fifo_0_empty_n)",
        ],
        &[],
    );
}

#[test]
fn build_child_instance_connects_one_channel_array_istream_peek_inputs() {
    // Vitis uses scalar pins for a one-channel array, including its peek ports.
    check_instance(
        "one",
        &[("in[0]", Istream, "q[0]")],
        Some(
            "module one(\n\
             input wire ap_clk,\n\
             input wire [32:0] in_s_dout,\n\
             input wire in_s_empty_n,\n\
             output wire in_s_read,\n\
             input wire [32:0] in_peek_dout,\n\
             input wire in_peek_empty_n,\n\
             output wire in_peek_read\n\
             ); endmodule",
        ),
        None,
        &[
            ".in_s_dout(q_0_dout)",
            ".in_peek_dout(q_0_dout)",
            ".in_peek_empty_n(q_0_empty_n)",
        ],
        &[],
    );
}

#[test]
fn build_child_instance_passes_stream_ports_through_with_s_infix() {
    // A bare FIFO wire would be an undeclared one-bit net at this boundary.
    check_instance(
        "Add",
        &[("a_int", Istream, "a_ext"), ("c_int", Ostream, "c_ext")],
        Some(
            "module Add(\n\
             input wire ap_clk,\n\
             input wire [32:0] a_int_s_dout,\n\
             input wire a_int_s_empty_n,\n\
             output wire a_int_s_read,\n\
             input wire [32:0] a_int_peek_dout,\n\
             input wire a_int_peek_empty_n,\n\
             output wire a_int_peek_read,\n\
             output wire [32:0] c_int_s_din,\n\
             input wire c_int_s_full_n,\n\
             output wire c_int_s_write\n\
             ); endmodule",
        ),
        Some(
            "module Mid(\n\
             input wire [32:0] a_ext_s_dout,\n\
             input wire a_ext_s_empty_n,\n\
             output wire a_ext_s_read,\n\
             input wire [32:0] a_ext_peek_dout,\n\
             input wire a_ext_peek_empty_n,\n\
             output wire [32:0] c_ext_s_din,\n\
             input wire c_ext_s_full_n,\n\
             output wire c_ext_s_write\n\
             ); endmodule",
        ),
        &[
            ".a_int_s_dout(a_ext_s_dout)",
            ".a_int_peek_dout(a_ext_peek_dout)",
            ".c_int_s_din(c_ext_s_din)",
        ],
        &["a_ext_dout"],
    );
}

#[test]
fn build_child_instance_passes_array_stream_ports_through_without_infix() {
    // Array lanes omit the scalar infix and put the index after peek.
    check_instance(
        "Inner",
        &[
            ("in_q0[0]", Istream, "in_q[0]"),
            ("out_q[0]", Ostream, "out_q[0]"),
        ],
        Some(
            "module Inner(\n\
             input wire ap_clk,\n\
             input wire [64:0] in_q0_0_dout,\n\
             input wire in_q0_0_empty_n,\n\
             output wire in_q0_0_read,\n\
             input wire [64:0] in_q0_peek_0_dout,\n\
             input wire in_q0_peek_0_empty_n,\n\
             output wire [64:0] out_q_0_din,\n\
             input wire out_q_0_full_n,\n\
             output wire out_q_0_write\n\
             ); endmodule",
        ),
        Some(
            "module Stage(\n\
             input wire ap_clk,\n\
             input wire [64:0] in_q_0_dout,\n\
             input wire in_q_0_empty_n,\n\
             output wire in_q_0_read,\n\
             input wire [64:0] in_q_peek_0_dout,\n\
             input wire in_q_peek_0_empty_n,\n\
             output wire [64:0] out_q_0_din,\n\
             input wire out_q_0_full_n,\n\
             output wire out_q_0_write\n\
             ); endmodule",
        ),
        &[
            ".in_q0_0_dout(in_q_0_dout)",
            ".in_q0_peek_0_dout(in_q_peek_0_dout)",
            ".out_q_0_din(out_q_0_din)",
        ],
        &["in_q_0_s_dout", "in_q_0_peek_dout"],
    );
}

#[test]
fn build_child_instance_sanitizes_indexed_mmap_signals() {
    check_instance(
        "worker",
        &[("mem", Mmap, "chan[0]")],
        None,
        None,
        &[".m_axi_mem_ARADDR(m_axi_chan_0_ARADDR)"],
        &["m_axi_chan[0]"],
    );
}

#[test]
fn build_child_instance_connects_async_mmap_stream_ports() {
    // The bridge prepends a zero EoT bit to data and responses.
    // Both address ports share the instance offset.
    check_instance(
        "copy",
        &[("mem", AsyncMmap, "chan[0]")],
        Some(
            "module copy(\n\
             input wire ap_clk,\n\
             output wire [63:0] mem_read_addr_s_din,\n\
             input wire mem_read_addr_s_full_n,\n\
             output wire mem_read_addr_s_write,\n\
             input wire [63:0] mem_read_addr_offset,\n\
             input wire [512:0] mem_read_data_s_dout,\n\
             input wire mem_read_data_s_empty_n,\n\
             output wire mem_read_data_s_read,\n\
             input wire [512:0] mem_read_data_peek_dout,\n\
             input wire mem_read_data_peek_empty_n,\n\
             output wire mem_write_addr_s_write,\n\
             input wire [63:0] mem_write_addr_offset,\n\
             output wire [512:0] mem_write_data_s_din,\n\
             input wire mem_write_data_s_full_n,\n\
             input wire [8:0] mem_write_resp_s_dout,\n\
             input wire mem_write_resp_s_empty_n,\n\
             output wire mem_write_resp_s_read\n\
             ); endmodule",
        ),
        None,
        &[
            ".mem_read_addr_s_din(chan_0_read_addr__din)",
            ".mem_read_data_s_dout({1'b0, chan_0_read_data__dout})",
            ".mem_read_data_peek_dout({1'b0, chan_0_read_data__dout})",
            ".mem_write_resp_s_dout({1'b0, chan_0_write_resp__dout})",
            ".mem_read_addr_offset(copy_0__mem_offset)",
            ".mem_write_addr_offset(copy_0__mem_offset)",
        ],
        &[".m_axi_mem_"],
    );
}

#[test]
fn build_child_instance_connects_async_mmap_slot_axi_ports() {
    for pin in ["mem_Copy_0_offset", "mem_Copy_0_r"] {
        check_instance(
            "SLOT_X0Y2_SLOT_X0Y2",
            &[("mem_Copy_0", AsyncMmap, "chan[0]")],
            Some(&format!(
                "module SLOT_X0Y2_SLOT_X0Y2(\n\
                 input wire ap_clk,\n\
                 input wire [63:0] {pin}\n\
                 ); endmodule"
            )),
            None,
            &[
                &format!(".{pin}(SLOT_X0Y2_SLOT_X0Y2_0__mem_Copy_0_offset)"),
                ".m_axi_mem_Copy_0_AWADDR(m_axi_chan_0_AWADDR)",
                ".m_axi_mem_Copy_0_AWVALID(m_axi_chan_0_AWVALID)",
            ],
            &[],
        );
    }
}

#[test]
fn build_child_instance_uses_vitis_2025_offset_spelling_when_present() {
    // HLS 2025.1 changed the child pin spelling. The instance still uses the same offset pipeline.
    check_instance(
        "Mmap2Stream",
        &[("mmap", Mmap, "a")],
        Some(
            "module Mmap2Stream(input wire ap_clk, input wire [63:0] mmap_r, \
         output wire [63:0] m_axi_mmap_AWADDR); endmodule",
        ),
        None,
        &[".mmap_r(Mmap2Stream_0__mmap_offset)"],
        &[".mmap_offset("],
    );
}

/// Exercise the shared offset policy through the parsed child RTL.
#[test]
fn direct_mmap_offset_port_follows_naming_fixture() {
    let direct_mmap_offset_port = |module: Option<&VerilogModule>, base: &str| {
        let ports = module.map(|module| ModulePorts::new(module, None, None));
        let MmapPins::Direct(pin) = MmapPins::resolve(ports.as_ref(), base, Mmap) else {
            panic!("plain mmap must use a direct offset");
        };
        pin
    };
    let fixture = include_str!("../../../../../tapa-ir/testdata/naming_conventions.tsv");
    let mut checked = 0;
    for line in fixture
        .lines()
        .filter(|line| line.starts_with("direct_offset_port\t"))
    {
        let fields: Vec<&str> = line.split('\t').collect();
        let (base, candidates) = (fields[1], &fields[2..]);
        assert!(candidates.len() >= 2, "probe list needs candidates: {line}");
        // A child that declares exactly one candidate gets that pin.
        for expected in candidates {
            let rtl = VerilogModule::parse(&format!(
                "module Child(input wire [63:0] {expected}); endmodule"
            ))
            .unwrap();
            assert_eq!(
                direct_mmap_offset_port(Some(&rtl), base),
                *expected,
                "line: {line}"
            );
        }
        // Several candidates resolve in fixture probe order; a child
        // without any keeps the first (conventional) spelling.
        let all = candidates
            .iter()
            .map(|candidate| format!("input wire [63:0] {candidate}"))
            .collect::<Vec<_>>()
            .join(", ");
        let rtl = VerilogModule::parse(&format!("module Child({all}); endmodule")).unwrap();
        assert_eq!(
            direct_mmap_offset_port(Some(&rtl), base),
            candidates[0],
            "line: {line}"
        );
        assert_eq!(
            direct_mmap_offset_port(None, base),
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

#[test]
fn build_child_instance_keeps_conventional_offset_spelling() {
    check_instance(
        "Mmap2Stream",
        &[("mmap", Mmap, "a")],
        Some(
            "module Mmap2Stream(input wire ap_clk, input wire [63:0] mmap_offset, \
         output wire [63:0] m_axi_mmap_AWADDR); endmodule",
        ),
        None,
        &[".mmap_offset(Mmap2Stream_0__mmap_offset)"],
        &[],
    );
}
