//! `kernel.xml` port projection + `m_axi` bus-parameter block for
//! `tapa pack`.
//!
//! Projects task ports into kernel XML, expands channel arrays, and
//! emits bus parameters for every `m_axi` port.

use std::collections::{BTreeMap, BTreeSet};
use tapa_ir::graph::RING_SHAPE_SUFFIX;
use tapa_ir::port::{channel_index, ControlNames};
use tapa_ir::{ArgCategory, Port, Target};
use tapa_xilinx::{KernelXmlPort, PortCategory};

/// An RTL master and its optional data width.
type Bus<'a> = (&'a str, Option<u32>);

/// Project the top interface into the `KernelXmlPort` shape
/// `tapa_xilinx::emit_kernel_xml` expects, including the channel fan-out
/// unrolling for hmap ports.
///
/// `m_axi_bases` names the M-AXI ports the generated RTL actually declares,
/// each with its data width, which an M-AXI port states over the element's;
/// an empty map means "take the ports at their declared fan-out".
pub(super) fn build_kernel_xml_ports(
    target: Target,
    ports: &[Port],
    controls: &ControlNames<'_>,
    m_axi_bases: &BTreeMap<&str, Option<u32>>,
) -> Vec<KernelXmlPort> {
    let check_users =
        target == Target::XilinxVitis && ports.iter().any(|p| p.name.ends_with(RING_SHAPE_SUFFIX));
    let mut memory_args = Vec::new();
    let (buses, overrides) = hmap_buses(ports, controls, m_axi_bases);
    // Count live lanes only. A sparse hmap can declare u32::MAX channels.
    let live = overrides.iter().map(|r| r.len().max(1)).sum::<usize>();
    let mut out = Vec::with_capacity(live.max(ports.len()));
    for (index, port) in ports.iter().enumerate() {
        use ArgCategory as Arg;
        // Rings are memory arguments. Frame views stay inside the graph.
        let category = match port.cat {
            _ if port.ring.is_some() => PortCategory::MAxi,
            Arg::Scalar => PortCategory::Scalar,
            Arg::Mmap | Arg::AsyncMmap => PortCategory::MAxi,
            Arg::Istream | Arg::Istreams | Arg::Iframes => PortCategory::IStream,
            Arg::Ostream | Arg::Ostreams | Arg::Oframes => PortCategory::OStream,
        };
        let mut emit = |name: String, width: Option<u32>| {
            if check_users && port.cat.is_mmap_like() {
                memory_args.push(out.len());
            }
            let ctype = if port.ring.is_some() {
                format!("{}*", port.ctype)
            } else {
                port.ctype.clone()
            };
            out.push(KernelXmlPort {
                name,
                category,
                width: width.unwrap_or(port.width),
                port: String::new(),
                ctype,
            });
        };
        if let Some(range) = overrides.get(index).filter(|r| !r.is_empty()) {
            for &(name, width) in &buses[range.clone()] {
                emit(name.to_owned(), width);
            }
        } else {
            for name in controls.kernel_arg_names(port, target) {
                let width = if category == PortCategory::MAxi {
                    m_axi_bases.get(name.as_str()).copied().flatten()
                } else {
                    port.plio_axis_width()
                };
                emit(name, width);
            }
        }
    }
    // XRT has only the final argument list. Even a second memory can
    // occupy one of a ring's natural names and force an escaped scalar.
    if !memory_args.is_empty() {
        let users = out.iter().map(|p| p.name.as_str()).collect::<BTreeSet<_>>();
        memory_args.retain(|&i| {
            tapa_ir::ring_registers(&out[i].name)
                .iter()
                .all(|r| users.contains(r.name.as_str()))
        });
        for i in memory_args {
            let ty = &mut out[i].ctype;
            let element = ty.strip_suffix('*').unwrap_or(ty);
            *ty = format!("tapa::mmap<{element}>");
        }
    }
    out
}

/// Resolve RTL overrides in name order, then emit in declaration order.
/// A bus named `a_0` can be channel zero of `a` or an unnumbered override
/// of another hmap `a_0`. Resolve the shorter base first. An ordinary
/// mmap such as `a[0]` also owns its exact bus before an hmap can claim it.
fn hmap_buses<'a>(
    ports: &[Port],
    controls: &ControlNames<'_>,
    m_axi_bases: &BTreeMap<&'a str, Option<u32>>,
) -> (Vec<Bus<'a>>, Vec<std::ops::Range<usize>>) {
    // Only canonical decimal suffixes are channel indices. Sorting by
    // this key keeps the live lanes of a sparse hmap in one numeric range
    // and still gives every exact bus name a unique position.
    fn lane(name: &str) -> (&str, Option<u32>) {
        name.rsplit_once('_')
            .and_then(|(base, digits)| channel_index(digits).map(|i| (base, Some(i))))
            .unwrap_or((name, None))
    }
    let channels = |p: &Port| p.chan_count.filter(|&n| n > 0 && p.cat.is_mmap_like());
    if m_axi_bases.is_empty() || !ports.iter().any(|p| channels(p).is_some()) {
        return Default::default();
    }
    let mut buses: Vec<_> = m_axi_bases
        .iter()
        .map(|(&name, &width)| (lane(name), (name, width)))
        .collect();
    buses.sort_unstable();
    let mut claimed = vec![false; buses.len()];
    let mut overrides = vec![0..0; ports.len()];
    let direct = |base: &str| buses.binary_search_by_key(&lane(base), |p| p.0);
    let mut hmaps = Vec::new();
    for (index, port) in ports.iter().enumerate() {
        if port.has_base_address() {
            let base = controls.memory(&port.name);
            if let Some(count) = channels(port) {
                hmaps.push((base, count, index));
            } else if let Ok(i) = direct(&base) {
                claimed[i] = true;
            }
        }
    }
    hmaps.sort_unstable();
    for (base, count, index) in hmaps {
        // A free direct bus wins. A shared one is the fallback when
        // no numbered lane is live.
        if let Ok(i) = direct(&base) {
            overrides[index] = i..i + 1;
            if !claimed[i] {
                continue;
            }
        }
        let [start, end] =
            [0, count].map(|limit| buses.partition_point(|p| p.0 < (base.as_ref(), Some(limit))));
        if start != end {
            claimed[start..end].fill(true);
            overrides[index] = start..end;
        }
    }
    (buses.into_iter().map(|(_, bus)| bus).collect(), overrides)
}

/// Add `HAS_BURST=0` and `SUPPORTS_NARROW_BURST=0` to each `m_axi` port.
pub(super) fn m_axi_param_block(ports: &[KernelXmlPort]) -> Vec<(String, Vec<(String, String)>)> {
    let params = vec![
        ("HAS_BURST".to_string(), "0".to_string()),
        ("SUPPORTS_NARROW_BURST".to_string(), "0".to_string()),
    ];
    ports
        .iter()
        .filter(|port| port.category == PortCategory::MAxi)
        .map(|port| (port.name.clone(), params.clone()))
        .collect()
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
        bases: &BTreeMap<&str, Option<u32>>,
    ) -> Vec<KernelXmlPort> {
        build_kernel_xml_ports(target, ports, &ControlNames::of_ports(ports, target), bases)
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
        let args = project(Target::XilinxVitis, &ports, &BTreeMap::new());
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
        let project = |target| project(target, &ports, &BTreeMap::new());
        assert_eq!(project(Target::XilinxVitis)[0].ctype, "tapa::mmap<int>");
        assert_eq!(project(Target::XilinxSlash)[0].ctype, "int*");
    }

    #[test]
    fn build_kernel_xml_ports_translates_categories() {
        let ports = vec![
            port("n", ArgCategory::Scalar, "int", 32),
            port("gmem", ArgCategory::Mmap, "int*", 512),
            port("i0", ArgCategory::Istream, "tapa::istream<int>", 32),
        ];
        let out = project(Target::XilinxVitis, &ports, &BTreeMap::new());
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
        let out = project(Target::XilinxVitis, &ports, &BTreeMap::new());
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
        let out = project(Target::XilinxVitis, &ports, &BTreeMap::new());
        assert_eq!(out[0].name, "chan_0");
        let block = m_axi_param_block(&out);
        assert_eq!(block[0].0, "chan_0");
    }

    #[test]
    fn a_channel_named_like_another_hmap_preserves_following_argument_ids() {
        let hmap = |name, count| Port {
            chan_count: Some(count),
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
    fn rtl_m_axi_bases_override_chan_count_unrolling() {
        let ports = vec![Port {
            chan_count: Some(12),
            ..port("mat_a", ArgCategory::Mmap, "int*", 512)
        }];
        let mut m_axi_bases = ["mat_a", "mat_a_11", "mat_a_2", "mat_a_01", "mat_a_12"]
            .map(|name| (name, None))
            .into();

        let xml_ports = project(Target::XilinxVitis, &ports, &m_axi_bases);
        assert_eq!(xml_ports.len(), 1);
        assert_eq!(xml_ports[0].name, "mat_a");

        let block = m_axi_param_block(&xml_ports);
        assert_eq!(block.len(), 1);
        assert_eq!(block[0].0, "mat_a");

        // Without a collapsed bus, keep live channels in argument order.
        m_axi_bases.remove("mat_a");
        let sparse = project(Target::XilinxVitis, &ports, &m_axi_bases);
        assert_eq!(sparse.len(), 2);
        assert_eq!(sparse[0].name, "mat_a_2");
        assert_eq!(sparse[1].name, "mat_a_11");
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

    #[test]
    fn m_axi_param_block_emits_default_burst_params_for_mmap_only() {
        let ports = vec![
            port("n", ArgCategory::Scalar, "int", 32),
            port("gmem", ArgCategory::Mmap, "int*", 512),
        ];
        let block = m_axi_param_block(&project(Target::XilinxVitis, &ports, &BTreeMap::new()));
        assert_eq!(block.len(), 1);
        assert_eq!(block[0].0, "gmem");
        assert!(block[0].1.iter().any(|(k, v)| k == "HAS_BURST" && v == "0"));
        assert!(block[0]
            .1
            .iter()
            .any(|(k, v)| k == "SUPPORTS_NARROW_BURST" && v == "0"));
    }
}
