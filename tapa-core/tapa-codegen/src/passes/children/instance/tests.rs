// In-src unit tests for child `ModuleInstance` assembly.

use super::*;
use tapa_ir::port::ArgCategory::{AsyncMmap, Istream, Mmap, Ostream, Scalar};
use tapa_rtl::VerilogModule;

/// Assemble one child from the same graph bindings and HLS declarations
/// that determine its wiring. With no parent RTL the streams use local FIFOs.
fn check_instance(
    child_name: &str,
    bindings: &[(&str, ArgCategory, &str)],
    child_pins: Option<&[&str]>,
    parent: Option<&str>,
    required: &[&str],
    forbidden: &[&str],
) {
    let args: BTreeMap<_, _> = bindings
        .iter()
        .map(|&(port, category, source)| (port.to_owned(), Arg::named(source.to_owned(), category)))
        .collect();
    let name = format!("{child_name}_0");
    let sig = InstanceSignals::new(&name, false);
    let parse = |text: &str| VerilogModule::parse(text).unwrap();
    let child_rtl = child_pins.map(|pins| {
        let pins = pins.join(",\n");
        parse(&format!(
            "module {child_name}(\ninput wire ap_clk,\n{pins}\n); endmodule"
        ))
    });
    let parent_rtl = parent.map(parse);
    let parent = parent_rtl
        .as_ref()
        .map(|module| ModulePorts::new(module, None, None));
    let ports = child_rtl
        .as_ref()
        .map(|module| ModulePorts::new(module, None, None));
    let wires = WireNames {
        prefix: "__tapa_".into(),
        ..WireNames::default()
    };
    let text = ChildInstance {
        child_name,
        ports: ports.as_ref(),
        sig: &sig,
        args: &args,
    }
    .build(
        &mut tapa_rtl::mutation::MutableModule::from_interface(parse("module parent(); endmodule"))
            .declarations(),
        |port, parent| {
            [ChildMmap {
                parent,
                wires: &wires,
                interface: child_memory_interface(None, port, None),
                prefix: m_axi::wire_prefix(parent),
                data_width: 64,
                shared_ids: None,
            }]
        },
        |name| {
            parent
                .as_ref()
                .map_or_else(|| StreamSource::Fifo(name), StreamSource::Forwarded)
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
            ".ap_start(__tapa_i0_ap_start)",
            ".ap_done(__tapa_i0_ap_done)",
            ".size(__tapa_i0_size_arg)",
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
        Some(&[
            &output_pins("[32:0]", "data_out_s"),
            "input wire [32:0] data_out_peek",
        ]),
        None,
        &[".data_out_peek(33'd0)"],
        &[],
    );
}

#[test]
fn build_child_instance_sanitizes_indexed_stream_names() {
    check_instance(
        "worker",
        &[("qs[24]_Network", Istream, "qs[24]_Network")],
        Some(&[
            "input wire qs_24_Network_s_dout",
            "input wire qs_24_Network_s_empty_n",
            "output wire qs_24_Network_s_read",
        ]),
        None,
        &[".qs_24_Network_s_dout(qs_24_Network_dout)"],
        &["qs[24]"],
    );
}

// Keep HLS spellings explicit. A peek group can omit the read output.
fn peek_input(range: &str, name: &str, peek: &str) -> String {
    format!(
        "input wire {range} {name}_dout,\n\
         input wire {name}_empty_n,\n\
         output wire {name}_read,\n\
         input wire {range} {peek}_dout,\n\
         input wire {peek}_empty_n"
    )
}

fn output_pins(range: &str, name: &str) -> String {
    format!(
        "output wire {range} {name}_din,\n\
         input wire {name}_full_n,\n\
         output wire {name}_write"
    )
}

#[test]
fn build_child_instance_connects_istream_peek_inputs() {
    check_instance(
        "switch",
        &[("pkt_in_q0", Istream, "fifo_0")],
        Some(&[&peek_input("", "pkt_in_q0", "pkt_in_q0_peek")]),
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
        Some(&[&peek_input("", "in_q_0", "in_q_peek_0")]),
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
        Some(&[
            &peek_input("[32:0]", "in_s", "in_peek"),
            "output wire in_peek_read",
        ]),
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
        Some(&[
            &peek_input("[32:0]", "a_int_s", "a_int_peek"),
            "output wire a_int_peek_read",
            &output_pins("[32:0]", "c_int_s"),
        ]),
        Some(&format!(
            "module Mid(\n{},\n{}\n); endmodule",
            peek_input("[32:0]", "a_ext_s", "a_ext_peek"),
            output_pins("[32:0]", "c_ext_s"),
        )),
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
        Some(&[
            &peek_input("[64:0]", "in_q0_0", "in_q0_peek_0"),
            &output_pins("[64:0]", "out_q_0"),
        ]),
        Some(&format!(
            "module Stage(\ninput wire ap_clk,\n{},\n{}\n); endmodule",
            peek_input("[64:0]", "in_q_0", "in_q_peek_0"),
            output_pins("[64:0]", "out_q_0"),
        )),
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
        Some(&[
            &output_pins("[63:0]", "mem_read_addr_s"),
            "input wire [63:0] mem_read_addr_offset",
            &peek_input("[512:0]", "mem_read_data_s", "mem_read_data_peek"),
            "output wire mem_write_addr_s_write",
            "input wire [63:0] mem_write_addr_offset",
            "output wire [512:0] mem_write_data_s_din",
            "input wire mem_write_data_s_full_n",
            "input wire [8:0] mem_write_resp_s_dout",
            "input wire mem_write_resp_s_empty_n",
            "output wire mem_write_resp_s_read",
        ]),
        None,
        &[
            ".mem_read_addr_s_din(__tapa_bus_async_chan_0_read_addr__din)",
            ".mem_read_data_s_dout({1'b0, __tapa_bus_async_chan_0_read_data__dout})",
            ".mem_read_data_peek_dout({1'b0, __tapa_bus_async_chan_0_read_data__dout})",
            ".mem_write_resp_s_dout({1'b0, __tapa_bus_async_chan_0_write_resp__dout})",
            ".mem_read_addr_offset(__tapa_i0_mem_offset)",
            ".mem_write_addr_offset(__tapa_i0_mem_offset)",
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
            Some(&[&format!("input wire [63:0] {pin}")]),
            None,
            &[
                &format!(".{pin}(__tapa_i0_mem_Copy_0_offset)"),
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
        Some(&[
            "input wire [63:0] mmap_r",
            "output wire [63:0] m_axi_mmap_AWADDR",
        ]),
        None,
        &[".mmap_r(__tapa_i0_mmap_offset)"],
        &[".mmap_offset("],
    );
}

#[path = "../../../../../tapa-ir/tests/common/direct_offsets.rs"]
mod direct_offsets;

#[test]
fn direct_mmap_offset_port_follows_naming_fixture() {
    direct_offsets::check(|base, rtl| {
        let module = rtl.map(|s| VerilogModule::parse(s).unwrap());
        let ports = module
            .as_ref()
            .map(|module| ModulePorts::new(module, None, None));
        let (_, MmapPins::Direct(pin)) = MmapPins::resolve(ports.as_ref(), base, Mmap) else {
            panic!("plain mmap must use a direct offset");
        };
        pin
    });
}

#[test]
fn build_child_instance_keeps_conventional_offset_spelling() {
    check_instance(
        "Mmap2Stream",
        &[("mmap", Mmap, "a")],
        Some(&[
            "input wire [63:0] mmap_offset",
            "output wire [63:0] m_axi_mmap_AWADDR",
        ]),
        None,
        &[".mmap_offset(__tapa_i0_mmap_offset)"],
        &[],
    );
}
