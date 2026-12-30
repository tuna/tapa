//! `kernel.xml` port projection + `m_axi` bus-parameter block for
//! `tapa pack`.
//!
//! Projects task ports into kernel XML, expands channel arrays, and
//! emits bus parameters for every `m_axi` port.

use std::collections::HashMap;
use tapa_ir::port::ControlNames;
use tapa_ir::{ArgCategory, Port, Target};
use tapa_protocol::M_AXI_PREFIX;
use tapa_xilinx::{KernelXmlPort, PortCategory};

/// Keep host argument order, including every channel of an hmap. The
/// physical master supplies the data width, which can exceed one element.
pub(super) fn build_kernel_xml_ports(
    target: Target,
    ports: &[Port],
    controls: &ControlNames<'_>,
    m_axi_bases: &HashMap<&str, Option<u32>>,
) -> Result<Vec<KernelXmlPort>, String> {
    let mut out = Vec::with_capacity(ports.len().max(m_axi_bases.len()));
    for port in ports {
        use ArgCategory as Arg;
        // Rings are memory arguments. Frame views stay inside the graph.
        let category = match port.cat {
            _ if port.ring.is_some() => PortCategory::MAxi,
            Arg::Scalar => PortCategory::Scalar,
            Arg::Mmap | Arg::AsyncMmap => PortCategory::MAxi,
            Arg::Istream | Arg::Istreams | Arg::Iframes => PortCategory::IStream,
            Arg::Ostream | Arg::Ostreams | Arg::Oframes => PortCategory::OStream,
        };
        for (lane, mut name) in controls.kernel_arg_names(port, target).enumerate() {
            let width = if category == PortCategory::MAxi {
                let mut bus = m_axi_bases.get(name.as_str());
                if let (None, Arg::Mmap, Some(count)) = (bus, port.cat, port.chan_count) {
                    // A single-channel custom master can be unnumbered.
                    let base = controls.memory(&port.name);
                    bus = m_axi_bases.get(base.as_ref());
                    if count != 1 || bus.is_none() {
                        return Err(format!(
                            "hmap `{}` channel {lane} requires M-AXI master `{M_AXI_PREFIX}{name}`",
                            port.name
                        ));
                    }
                    name = base.into_owned();
                }
                bus.copied().flatten()
            } else {
                port.plio_axis_width()
            };
            out.push(KernelXmlPort {
                name,
                category,
                width: width.unwrap_or(port.width),
                port: String::new(),
                ctype: match (port.ring, target) {
                    (Some(_), Target::XilinxVitis) => {
                        format!("{}{}>", tapa_ir::graph::RING_TYPE_PREFIX, port.ctype)
                    }
                    (Some(_), _) => format!("{}*", port.ctype),
                    (None, _) => port.ctype.clone(),
                },
            });
        }
    }
    Ok(out)
}

/// The registers of the top's rings, after every argument, at the offsets
/// HLS gave them in the control slave `control_s_axi` (its Verilog).
pub(super) fn ring_register_ports<'a>(
    rings: &[tapa_ir::Ring],
    controls: &ControlNames<'_>,
    args: &[KernelXmlPort],
    top: &tapa_rtl::VerilogModule,
    files: impl Iterator<Item = Result<(&'a std::path::Path, String), String>>,
) -> Result<Vec<KernelXmlPort>, String> {
    let registers: Vec<_> = rings
        .iter()
        .flat_map(|r| controls.ring_registers(&r.port))
        .collect();
    // HLS folds case in its register constants. Recover the counter aliases
    // in the same order as the slave, including every live memory lane.
    let names = args
        .iter()
        .filter_map(|arg| match arg.category {
            PortCategory::MAxi => Some(controls.offset(&arg.name)),
            PortCategory::Scalar | PortCategory::Register { .. } => Some(arg.name.clone()),
            PortCategory::IStream | PortCategory::OStream => None,
        })
        .chain(registers.iter().map(|r| r.name.clone()))
        .collect::<Vec<_>>();
    let kernel = tapa_rtl::module::identifier(&top.name);
    let slave = format!("{kernel}_control_s_axi");
    let offsets = tapa_protocol::select_control_registers(
        kernel,
        top.body(),
        &names,
        Some(&slave),
        files,
        std::convert::identity,
    )?;
    // The HLS slave fixes offsets. The final AXIS and memory names in
    // kernel.xml determine which registers XRT and cosimulation can see.
    let published = ControlNames::new(args.iter().map(|p| p.name.as_str()));
    let exposed = rings
        .iter()
        .flat_map(|r| published.ring_registers(&controls.memory(&r.port)));
    let mut out = Vec::with_capacity(registers.len());
    for (register, public) in registers.into_iter().zip(exposed) {
        let offset = offsets
            .get(&register.name)
            .or_else(|| offsets.get(&register.name.to_lowercase()))
            .ok_or_else(|| format!("the control slave has no register `{}`", register.name))?;
        out.push(KernelXmlPort {
            name: public.name,
            category: PortCategory::Register {
                offset: u64::from(*offset),
            },
            width: register.bits,
            port: String::new(),
            ctype: format!("uint{}_t", register.bits),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testutil::port;

    fn project(
        target: Target,
        ports: &[Port],
        bases: &HashMap<&str, Option<u32>>,
    ) -> Vec<KernelXmlPort> {
        build_kernel_xml_ports(target, ports, &ControlNames::of_ports(ports, target), bases)
            .unwrap()
    }

    #[test]
    fn ring_counter_skips_a_case_colliding_scalar_in_the_control_slave() {
        let ports = [
            port("Q_host_frames", ArgCategory::Scalar, "int", 32),
            Port {
                aie_plio: Some(32),
                ..port("q_kernel_frames", ArgCategory::Ostream, "int", 32)
            },
            Port {
                chan_count: Some(2),
                ..port("q_ring_shape", ArgCategory::Istreams, "int", 32)
            },
            Port {
                ring: Some(4),
                ..port("q", ArgCategory::Istream, "int", 32)
            },
        ];
        let ring = tapa_ir::Ring {
            port: "q".into(),
            input: true,
            frame: 8,
            slots: 4,
        };
        let args = project(Target::XilinxVitis, &ports, &HashMap::new());
        assert_eq!(args.last().unwrap().ctype, "tapa::stream<int>");
        let slave = "module Child;
            localparam ADDR_Q_HOST_FRAMES_R_DATA_0 = 6'h30;
            endmodule
            module Top_control_s_axi;
            localparam
            ADDR_Q_HOST_FRAMES_DATA_0   = 6'h10,
            ADDR_Q_OFFSET_DATA_0        = 6'h18,
            ADDR_Q_HOST_FRAMES_R_DATA_0 = 6'h24,
            ADDR_Q_KERNEL_FRAMES_DATA_0 = 6'h2c,
            ADDR_Q_RING_SHAPE_DATA_0    = 6'h34;
            endmodule";
        let rings = [ring];
        let controls = ControlNames::of_ports(&ports, Target::XilinxVitis);
        let top = tapa_rtl::VerilogModule::parse_task(
            "module Helper; Child h(); endmodule module Top; Actual channels[0:1](); endmodule",
            "Top",
        )
        .unwrap();
        let selected = |files: &[(&str, &str)]| {
            ring_register_ports(
                &rings,
                &controls,
                &args,
                &top,
                files
                    .iter()
                    .map(|&(name, rtl)| Ok((std::path::Path::new(name), rtl.to_owned()))),
            )
        };
        let file = "Top_control_s_axi.v";
        let registers = |rtl: &str| selected(&[(file, rtl)]);
        let unresolved = slave.replace("6'h24", "6'h20 + STEP");
        assert!(registers(&unresolved)
            .unwrap_err()
            .contains("ADDR_Q_HOST_FRAMES_R_DATA_0"));
        // A shared file can contain a decoy with the conventional name.
        let renamed = slave
            .replace("module Top_control_s_axi", "module Actual")
            .replace("module Child", "module Top_control_s_axi");
        let registers = registers(slave).unwrap();
        assert_eq!(selected(&[(file, &renamed)]).unwrap(), registers);
        let (decoy, active) = renamed.split_at(renamed.find("module Actual").unwrap());
        assert_eq!(
            selected(&[(file, decoy), ("s_axi_control.v", active)]).unwrap(),
            registers
        );
        assert_eq!(registers[0].name, "q_host_frames");
        assert_eq!(
            registers[0].category,
            PortCategory::Register { offset: 0x24 }
        );
        // A lifted stream reserves the XML name after HLS assigned the address.
        assert_eq!(registers[1].name, "q_kernel_frames_tapa");
        assert_eq!(
            registers[1].category,
            PortCategory::Register { offset: 0x2c }
        );
    }

    #[test]
    fn matching_scalar_names_do_not_turn_a_memory_lane_into_a_ring() {
        let ports = [
            port("q[0]", ArgCategory::Mmap, "int*", 32),
            port("q_0_host_frames", ArgCategory::Mmap, "int*", 32),
            port("q_0_host_frames_tapa", ArgCategory::Scalar, "int", 32),
            port("q_0_kernel_frames", ArgCategory::Scalar, "int", 32),
            port("q_0_ring_shape", ArgCategory::Scalar, "uint64_t", 64),
        ];
        let project = |target| project(target, &ports, &HashMap::new());
        assert_eq!(project(Target::XilinxVitis)[0].ctype, "int*");
        assert_eq!(project(Target::XilinxSlash)[0].ctype, "int*");
    }

    #[test]
    fn build_kernel_xml_ports_translates_categories() {
        let ports = vec![
            port("n", ArgCategory::Scalar, "int", 32),
            port("gmem", ArgCategory::Mmap, "int*", 512),
            port("i0", ArgCategory::Istream, "tapa::istream<int>", 32),
        ];
        let out = project(Target::XilinxVitis, &ports, &HashMap::new());
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0].category, PortCategory::Scalar));
        assert!(matches!(out[1].category, PortCategory::MAxi));
        assert!(matches!(out[2].category, PortCategory::IStream));
    }

    #[test]
    fn build_kernel_xml_ports_unrolls_chan_count() {
        let ports = [
            Port {
                chan_count: Some(0),
                ..port("unused", ArgCategory::Istreams, "int", 32)
            },
            Port {
                chan_count: Some(3),
                chan_size: Some(1024),
                ..port("gmem", ArgCategory::Mmap, "int*", 64)
            },
            Port {
                chan_count: Some(2),
                ..port("q", ArgCategory::Ostreams, "int", 32)
            },
            port("q_0", ArgCategory::Mmap, "int*", 64),
            port("q_0_tapa", ArgCategory::Scalar, "int", 32),
        ];
        let masters = ["gmem_0", "gmem_1", "gmem_2"]
            .map(|name| (name, None))
            .into();
        let out = project(Target::XilinxVitis, &ports, &masters);
        assert_eq!(
            out.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            [
                "gmem_0",
                "gmem_1",
                "gmem_2",
                "q_0_tapa_tapa",
                "q_1",
                "q_0",
                "q_0_tapa"
            ]
        );
    }

    #[test]
    fn build_kernel_xml_ports_sanitizes_indexed_names() {
        let ports = vec![port("chan[0]", ArgCategory::Mmap, "int*", 64)];
        let out = project(Target::XilinxVitis, &ports, &HashMap::new());
        assert_eq!(out[0].name, "chan_0");
    }

    #[test]
    fn a_channel_named_like_another_hmap_preserves_following_argument_ids() {
        let hmap = |name, count| Port {
            chan_count: Some(count),
            chan_size: Some(1024),
            ..port(name, ArgCategory::Mmap, "int*", 32)
        };
        let mut ports = [
            hmap("a", 12),
            hmap("a_10", 2),
            hmap("a_10_1", 2),
            port("b[0]", ArgCategory::Mmap, "int*", 32),
            hmap("b_0", 2),
            port("b_0_1", ArgCategory::Mmap, "int*", 32),
            hmap("c[1]_bank", 2),
            port("c_1_bank_0", ArgCategory::Mmap, "int*", 32),
            port("c[1]_bank_0_tapa", ArgCategory::Mmap, "int*", 32),
            port("scale", ArgCategory::Scalar, "int", 32),
        ];
        let memories = ports.len() - 1;
        let names = |p: &Port| {
            let direct = match p.name.as_str() {
                "b_0_1" => Some("b_0_1_tapa"),
                "c_1_bank_0" => Some("c_1_bank_0_tapa_tapa"),
                _ => None,
            };
            p.kernel_arg_names(Target::XilinxVitis)
                .map(move |name| direct.map_or(name, String::from))
        };
        let names_in_rtl = ports[..memories].iter().flat_map(names).collect::<Vec<_>>();
        let buses = names_in_rtl
            .iter()
            .map(|name| (name.as_str(), None))
            .collect();
        for _ in 0..2 {
            let xml = project(Target::XilinxVitis, &ports, &buses);
            assert_eq!(
                xml.into_iter().map(|p| p.name).collect::<Vec<_>>(),
                ports.iter().flat_map(names).collect::<Vec<_>>()
            );
            ports[..memories].reverse();
        }
    }

    #[test]
    fn hmap_masters_cannot_shift_the_next_argument() {
        let project = |channels, bases: &HashMap<&str, Option<u32>>| {
            let target = Target::XilinxVitis;
            let ports = [
                Port {
                    chan_count: Some(channels),
                    chan_size: Some(1024),
                    ..port("dst", ArgCategory::Mmap, "float*", 32)
                },
                port("n", ArgCategory::Scalar, "int", 32),
            ];
            build_kernel_xml_ports(
                target,
                &ports,
                &ControlNames::of_ports(&ports, target),
                bases,
            )
        };
        let mut masters = [
            ("dst", Some(128)),
            ("dst_1", None),
            ("dst_0", Some(64)),
            ("dst_02", None),
            ("dst_3", None),
        ]
        .into();
        let args = project(2, &masters).unwrap();
        assert_eq!(
            args.iter()
                .map(|p| (p.name.as_str(), p.width))
                .collect::<Vec<_>>(),
            [("dst_0", 64), ("dst_1", 32), ("n", 32)]
        );
        for count in [3, u32::MAX] {
            let error = project(count, &masters).unwrap_err();
            assert!(
                error.contains("channel 2") && error.contains("m_axi_dst_2"),
                "{error}"
            );
        }
        masters.remove("dst_0");
        assert!(project(2, &masters).unwrap_err().contains("m_axi_dst_0"));
        let single = project(1, &masters).unwrap();
        assert_eq!((single[0].name.as_str(), single[0].width), ("dst", 128));
    }

    /// kernel.xml states an M-AXI port's bus as the RTL declares it: HLS
    /// gives a 96-bit element a 128-bit bus, which the link wires up.
    #[test]
    fn an_m_axi_port_states_its_rtl_data_width() {
        // x[0] and the scalar x_0 have distinct pins x_0_offset and x_0.
        let ports = [
            port("x[0]", ArgCategory::Mmap, "Vec3*", 96),
            port("x_0", ArgCategory::Scalar, "short", 16),
            port("y_0", ArgCategory::Ostream, "tapa::ostream<int>", 32),
            port("y[0]", ArgCategory::Mmap, "Vec3*", 96),
        ];
        let buses = ["x_0", "y_0"].map(|name| (name, Some(128)));
        let xml = project(Target::XilinxVitis, &ports, &buses.into());
        assert_eq!(
            xml.iter().map(|p| p.width).collect::<Vec<_>>(),
            [128, 16, 32, 128]
        );
    }
}
