//! FIFO instantiation and connection.

use std::collections::BTreeMap;

use crate::error::CodegenError;
use crate::rtl_state::routing_id_bits;
use crate::state::ModuleTable;
use tapa_ir::{floorplanned_fifo_storage_depth, FifoBindings, FloorplanResult, RoutedChannel};

use super::frames::{
    build_frame_channel_instance, declare_frame_channel_wires, frame_channel, join_streams,
    FrameChannel,
};
use tapa_protocol::{
    stream_ports, PortDir, StreamPort, HANDSHAKE_CLK, HANDSHAKE_RST, ISTREAM_PORTS, OSTREAM_PORTS,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{
    Direction::{Input, Output},
    Port, Width,
};
use tapa_rtl::BuilderError;

/// Index the physical top's stream routes once, before any task is rewritten.
/// A split frame channel pipelines its copy stream between the two halves.
pub(super) fn stream_crossings(
    graph: &tapa_ir::TaskGraph,
    floorplan: &FloorplanResult,
) -> Result<BTreeMap<String, u32>, CodegenError> {
    let streams = graph.fifo_bindings(&graph.tasks[&graph.top]);
    let mut levels = BTreeMap::new();
    for route in &floorplan.routes {
        let RoutedChannel::Stream { fifo } = &route.channel else {
            continue;
        };
        let depth = streams
            .get(fifo.as_str())
            .and_then(FifoBindings::stream_depth)
            .ok_or_else(|| {
                super::invalid_floorplan(format!(
                    "stream route names unknown internal FIFO `{fifo}`"
                ))
            })?;
        let describe = || format!("stream `{fifo}`");
        let (source, destination) = super::route_endpoints(&route.route, describe)?;
        if source == destination {
            return Err(super::invalid_floorplan(format!(
                "stream `{fifo}` has a route despite co-located endpoints"
            )));
        }
        let level = super::handshake_level(route, depth, describe)?;
        if levels.insert(fifo.clone(), level).is_some() {
            return Err(super::invalid_floorplan(format!(
                "stream `{fifo}` has more than one route"
            )));
        }
    }
    Ok(levels)
}

/// The 10 `clk`/`reset`/`if_*` port connections a FIFO-compatible storage
/// instance takes. The connection side uses stream-suffix naming —
/// `{name}_dout`, `{name}_read`, … — matching how children and `connect_fifos`
/// declare wires.
fn fifo_port_args(name: &str) -> Vec<PortArg> {
    let mut ports = vec![
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("reset", HANDSHAKE_RST),
    ];
    for (pins, enable) in [
        (ISTREAM_PORTS, "if_read_ce"),
        (OSTREAM_PORTS, "if_write_ce"),
    ] {
        ports.extend(pins.iter().map(|pin| {
            let suffix = pin.suffix;
            PortArg::signal(format!("if{suffix}"), format!("{name}{suffix}"))
        }));
        ports.push(PortArg::new(enable, Expr::lit("1'b1")));
    }
    ports
}

/// Storage variants share the stream’s data width, pins and instance name.
/// A crossing always has Head and Tail, even at body level zero. A shallow
/// co-located FIFO needs extra space for the cycle of ready feedback.
fn build_fifo_instance(
    name: &str,
    width: u32,
    depth: u32,
    floorplanned: bool,
    crossing: Option<u32>,
) -> ModuleInstance {
    let name = sanitize_array_name(name);
    let mut params = vec![ParamArg::int("DATA_WIDTH", width)];
    let module = if let Some(level) = crossing {
        params.push(ParamArg::int("DEPTH", depth));
        params.push(ParamArg::int("BODY_LEVEL", level));
        "tapa_hs_pipeline"
    } else {
        let storage = if floorplanned {
            floorplanned_fifo_storage_depth(depth)
        } else {
            depth
        };
        params.push(ParamArg::int("ADDR_WIDTH", routing_id_bits(storage).max(1)));
        params.push(ParamArg::int("DEPTH", storage));
        if storage == depth {
            "fifo"
        } else {
            params.push(ParamArg::int("GRACE_PERIOD", 1u32));
            "fifo_almost_full"
        }
    };
    ModuleInstance::new(module, format!("{name}_fifo"))
        .with_params(params)
        .with_ports(fifo_port_args(&name))
}

/// A ring PLIO has no HLS declarations. Supply both sides of its adapter.
pub(super) fn add_plio_adapter(
    mm: &mut MutableModule,
    name: &str,
    width: u32,
    from_aie: bool,
) -> Result<(), CodegenError> {
    let name = sanitize_array_name(name);
    declare_stream_wires(
        mm,
        &name,
        crate::stream_wire_width(&name, width)?,
        stream_ports(!from_aie),
    )?;
    add_axis_adapter(mm, &name, width, from_aie, true)
}

/// Check existing HLS pins and supply the missing PLIO pins in connection
/// order. The adapter's FIFO carries payload bits plus end-of-transmission.
fn add_axis_adapter(
    mm: &mut MutableModule,
    name: &str,
    width: u32,
    input: bool,
    plio: bool,
) -> Result<(), CodegenError> {
    let (module, axis_side, stream_side, data, ready) = if input {
        ("axis_to_stream_adapter", "s", "m", Input, Output)
    } else {
        ("stream_to_axis_adapter", "m", "s", Output, Input)
    };
    let axis_width =
        tapa_protocol::axis_data_width(width).ok_or_else(|| CodegenError::StreamWidthOverflow {
            name: name.to_owned(),
            width,
        })?;
    let mut axis = Vec::new();
    for (suffix, direction, bits) in [
        ("TDATA", data, axis_width),
        ("TVALID", data, 1),
        ("TREADY", ready, 1),
        ("TLAST", data, 1),
    ] {
        let wire = format!("{name}_{suffix}");
        if plio || mm.inner.find_port(&wire).is_some() {
            mm.require_port(Port::new(&wire, direction, Width::bits(bits)))?;
        }
        // A PLIO marks every beat with TLAST, never a stream termination.
        let value = match (plio, input, suffix) {
            (true, true, "TLAST") => Expr::lit("1'b0"),
            (true, false, "TLAST") => {
                let unused = format!("{name}_eot_unused");
                mm.require_wire(&unused, 1)?;
                mm.drive(wire, Expr::lit("1'b1"));
                Expr::ident(unused)
            }
            _ => Expr::ident(wire),
        };
        let pin = format!("{axis_side}_axis_{}", suffix.to_ascii_lowercase());
        axis.push(PortArg::new(pin, value));
    }
    let stream = stream_ports(!input).iter().map(|pin| {
        let suffix = pin.suffix;
        PortArg::signal(
            format!("{stream_side}_stream{suffix}"),
            format!("{name}{suffix}"),
        )
    });
    let mut ports = vec![
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("reset", HANDSHAKE_RST),
    ];
    if input {
        ports.extend(axis);
        ports.extend(stream);
    } else {
        ports.extend(stream);
        ports.extend(axis);
    }
    mm.add_instance(
        ModuleInstance::new(module, format!("tapa_axis_{name}"))
            .with_params(vec![ParamArg::int("DATA_WIDTH", width)])
            .with_ports(ports),
    );
    Ok(())
}

/// Storage chosen for each FIFO in the parent. Wiring and ring movers
/// consume that same choice, including widths derived from child RTL.
pub(super) enum Channel {
    Frame { channel: FrameChannel, split: bool },
    Buffered { wire_width: u32 },
    Ring { element_width: u32, wire_width: u32 },
    External,
}

pub(super) type Channels<'a> = BTreeMap<&'a str, (FifoBindings<'a>, Channel)>;

/// Instantiate the storage before any external interface adapters.
pub(super) fn instantiate_fifos<'a>(
    graph: &'a tapa_ir::TaskGraph,
    modules: &mut ModuleTable,
    task_name: &str,
    floorplanned: bool,
    stream_levels: &BTreeMap<String, u32>,
) -> Result<Channels<'a>, CodegenError> {
    let task = &graph.tasks[task_name];
    let mut channels = Channels::new();
    for (name, fifo) in graph.fifo_bindings(task) {
        let level = stream_levels.get(name).copied();
        let add_fifo = |modules: &mut ModuleTable, width, depth, level| {
            if let Some(mm) = modules.get_mut(task_name) {
                mm.add_instance(build_fifo_instance(name, width, depth, floorplanned, level));
            }
        };
        let channel = if let Some(channel) = frame_channel(modules, name, &fifo)? {
            if let Some(mm) = modules.get_mut(task_name) {
                for part in channel.parts(level.is_some()) {
                    mm.add_instance(build_frame_channel_instance(name, &channel, part));
                }
            }
            if level.is_some() {
                add_fifo(
                    modules,
                    channel.copy_width,
                    tapa_ir::FrameChannel::COPY_DEPTH,
                    level,
                );
            }
            Channel::Frame {
                channel,
                split: level.is_some(),
            }
        } else if let Some(port) = fifo
            .port
            .filter(|p| task_name == graph.top && p.ring.is_some())
        {
            // The ring mover supplies the other end of this ordinary FIFO.
            let wire_width = crate::stream_wire_width(name, port.width)?;
            add_fifo(modules, wire_width, super::rings::RING_FIFO_DEPTH, None);
            Channel::Ring {
                element_width: port.width,
                wire_width,
            }
        } else if let Some(depth) = fifo.definition.depth {
            let producer = fifo
                .producer
                .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
            let wire_width = resolve_fifo_width(modules, &producer, name)?;
            add_fifo(modules, wire_width, depth, level);
            Channel::Buffered { wire_width }
        } else {
            Channel::External
        };
        channels.insert(name, (fifo, channel));
    }
    Ok(channels)
}

/// Resolve FIFO width from the producer child's attached RTL module.
///
/// Looks for the producer's bound stream port on the parsed child RTL and uses
/// its width, falling back to the producer task's topology port width. Errors
/// when neither yields a width, which for a well-formed program only happens
/// if the producer task, its instance, or its bound stream port is missing.
fn resolve_fifo_width(
    modules: &ModuleTable,
    producer: &tapa_ir::FifoEndpoint<'_>,
    fifo_name: &str,
) -> Result<u32, CodegenError> {
    let rtl = modules.get(&producer.reference.0).and_then(|module| {
        let header = &module.inner;
        let data = [OSTREAM_PORTS, ISTREAM_PORTS].map(|[data, ..]| data.suffix);
        let width =
            |port: &tapa_rtl::port::Port| port.bit_width_with_parameters(&header.parameters);
        if let Some(binding) = producer.binding {
            data.into_iter()
                .filter_map(|suffix| header.get_port_of(binding.port_name, suffix))
                .find_map(width)
        } else {
            // Incomplete external topology may lack a logical port. Use
            // the first stream data signal with a known width.
            header
                .ports
                .iter()
                .filter(|port| data.iter().any(|suffix| port.name.ends_with(suffix)))
                .find_map(width)
        }
    });
    rtl.or_else(|| {
        let task = producer.task?;
        let port = producer
            .binding
            .and_then(|binding| binding.port)
            .filter(|port| port.cat.is_output_stream())
            .or_else(|| task.ports.iter().find(|port| port.cat.is_output_stream()))?;
        tapa_protocol::stream_data_wire_width(port.width)
    })
    .ok_or_else(|| CodegenError::FifoWidthUnresolved(fifo_name.to_owned()))
}

/// Declare one side of an element stream. Only its data includes the
/// payload and the end-of-transmission bit.
pub(super) fn declare_stream_wires(
    mm: &mut MutableModule,
    name: &str,
    width: u32,
    pins: &[StreamPort],
) -> Result<(), BuilderError> {
    for pin in pins {
        mm.require_wire(format!("{name}{}", pin.suffix), pin.width(width))?;
    }
    Ok(())
}

/// Connect internal wires and bind the element side of external streams.
pub(super) fn connect_fifos(
    graph: &tapa_ir::TaskGraph,
    mut module: Option<&mut MutableModule>,
    task_name: &str,
    channels: &Channels<'_>,
) -> Result<(), CodegenError> {
    let top = task_name == graph.top;
    let axis = crate::uses_axis(graph, task_name);
    for (&name, (fifo, channel)) in channels {
        let input = fifo.consumer.is_some();
        let base = sanitize_array_name(name);
        let width = match channel {
            Channel::Buffered { wire_width } => input.then_some(*wire_width),
            Channel::Ring { wire_width, .. } => Some(*wire_width),
            Channel::Frame { channel, split } => {
                if let Some(mm) = module.as_deref_mut() {
                    declare_frame_channel_wires(mm, name, channel, *split)?;
                }
                None
            }
            Channel::External => None,
        };
        if let Some(width) = width {
            if let Some(mm) = module.as_deref_mut() {
                declare_stream_wires(mm, &base, width, ISTREAM_PORTS)?;
                declare_stream_wires(mm, &base, width, OSTREAM_PORTS)?;
            }
            continue;
        }
        if fifo.definition.depth.is_some() {
            continue;
        }
        let port = fifo
            .port
            .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
        if top && port.ring.is_some() {
            continue;
        }
        let Some(mm) = module.as_deref_mut() else {
            continue;
        };
        connect_external(
            mm,
            name,
            &base,
            crate::stream_wire_width(name, port.width)?,
            input,
        )?;
        if axis {
            add_axis_adapter(mm, &base, port.width, input, port.aie_plio.is_some())?;
            let keep = format!("{base}_TKEEP");
            if !input && mm.inner.find_port(&keep).is_some() {
                let keep_width = port.width.div_ceil(u8::BITS).max(1);
                mm.require_port(Port::new(&keep, Output, Width::bits(keep_width)))?;
                mm.drive(
                    keep,
                    Expr::lit(format!("{keep_width}'b{}", "1".repeat(keep_width as usize))),
                );
            }
        }
        if matches!(channel, Channel::Frame { .. }) {
            join_streams(mm, &base, &base);
        }
    }
    Ok(())
}

/// Bridge canonical FIFO wire names to the spelling used in this HLS header.
fn connect_external(
    mm: &mut MutableModule,
    name: &str,
    base: &str,
    width: u32,
    input: bool,
) -> Result<(), BuilderError> {
    let pins = stream_ports(!input);
    declare_stream_wires(mm, base, width, pins)?;
    for pin in pins {
        let Some(port) = mm.inner.get_port_of(name, pin.suffix) else {
            continue;
        };
        let external = port.name.clone();
        mm.require_port(Port::new(
            &external,
            pin.direction.into(),
            Width::bits(pin.width(width)),
        ))?;
        let wire = format!("{base}{}", pin.suffix);
        if external == wire {
            continue;
        }
        if pin.direction == PortDir::Input {
            mm.drive(wire, Expr::ident(external));
        } else {
            mm.drive(external, Expr::ident(wire));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::TopologyWithRtl;
    use tapa_rtl::mutation::MutableModule;

    #[test]
    fn fifo_instance_has_params() {
        let inst = build_fifo_instance("data_q", 32, 16, false, None);
        assert_eq!(inst.module_name, "fifo");
        assert_eq!(inst.instance_name, "data_q_fifo");
        assert_eq!(inst.params.len(), 3);
        // clk + reset + 4 read + 4 write = 10
        assert_eq!(inst.ports.len(), 10);
        let text = inst.to_string();
        assert!(text.contains(".ADDR_WIDTH(4)"), "got:\n{text}");
        assert!(text.contains(".if_read_ce(1'b1)"), "got:\n{text}");
        assert!(text.contains(".if_write_ce(1'b1)"), "got:\n{text}");
    }

    #[test]
    fn fifo_instance_addr_width_matches_depth() {
        let inst = build_fifo_instance("deep_q", 65, 4096, false, None);
        let text = inst.to_string();
        assert!(text.contains(".ADDR_WIDTH(12)"), "got:\n{text}");
        assert!(text.contains(".DEPTH(4096)"), "got:\n{text}");
    }

    #[test]
    fn zero_body_crossing_uses_head_and_tail_pipeline() {
        let inst = build_fifo_instance("data_q", 32, 16, true, Some(0));
        assert_eq!(inst.module_name, "tapa_hs_pipeline");
        assert!(
            inst.params
                .iter()
                .any(|param| param.param_name == "BODY_LEVEL" && param.value == Expr::int(0)),
            "BODY_LEVEL=0 must still instantiate the explicit Head/Tail module"
        );
    }

    #[test]
    fn positive_body_crossing_uses_head_body_tail_pipeline() {
        let inst = build_fifo_instance("data_q", 32, 16, true, Some(2));
        assert_eq!(inst.module_name, "tapa_hs_pipeline");
        assert!(inst
            .params
            .iter()
            .any(|param| param.param_name == "BODY_LEVEL" && param.value == Expr::int(2)));
    }

    #[test]
    fn floorplanned_shallow_colocated_fifo_registers_ready_without_data_pipeline() {
        let inst = build_fifo_instance("data_q", 33, 16, true, None);
        let text = inst.to_string();
        assert_eq!(inst.module_name, "fifo_almost_full");
        assert!(text.contains(".ADDR_WIDTH(5)"), "got:\n{text}");
        assert!(text.contains(".DEPTH(21)"), "got:\n{text}");
        assert!(text.contains(".GRACE_PERIOD(1)"), "got:\n{text}");
        assert!(!text.contains("BODY_LEVEL"), "got:\n{text}");
    }

    #[test]
    fn registered_ready_fifo_is_limited_to_floorplanned_shallow_colocated_streams() {
        let build = |depth, floorplanned, crossing_level| {
            build_fifo_instance("data_q", 33, depth, floorplanned, crossing_level)
        };

        assert_eq!(build(64, true, None).module_name, "fifo_almost_full");
        assert_eq!(build(65, true, None).module_name, "fifo");
        assert_eq!(build(16, false, None).module_name, "fifo");
        assert_eq!(build(16, true, Some(0)).module_name, "tapa_hs_pipeline");
    }

    #[test]
    fn fifo_instance_sanitizes_indexed_names() {
        let inst = build_fifo_instance("qs[24]_Network", 32, 16, false, None);
        let text = inst.to_string();
        assert!(text.contains("qs_24_Network_fifo"), "got:\n{text}");
        assert!(
            text.contains(".if_dout(qs_24_Network_dout)"),
            "got:\n{text}"
        );
        assert!(!text.contains("qs[24]"), "got:\n{text}");
    }

    fn adapter(name: &str, width: u32, input: bool) -> String {
        let mut mm = MutableModule::from_parsed(
            tapa_rtl::VerilogModule::parse("module m(); endmodule").unwrap(),
        );
        add_axis_adapter(&mut mm, name, width, input, false).unwrap();
        mm.emit().unwrap()
    }

    #[test]
    fn axis_requires_the_byte_aligned_payload_in_the_declared_direction() {
        let header = "module m #(parameter W=40)(input [W-1:0] data_TDATA); endmodule";
        let mut mm = MutableModule::from_parsed(tapa_rtl::VerilogModule::parse(header).unwrap());
        add_axis_adapter(&mut mm, "data", 33, true, false).unwrap();
        for (width, input) in [(41, true), (33, false)] {
            assert!(matches!(
                add_axis_adapter(&mut mm, "data", width, input, false),
                Err(CodegenError::RtlBuilder(
                    BuilderError::ConflictingDeclaration { .. }
                ))
            ));
        }
    }

    #[test]
    fn axis_input_adapter() {
        let text = adapter("data_in", 32, true);
        assert!(text.contains("axis_to_stream_adapter #("));
        assert!(text.contains(".DATA_WIDTH(32)"), "got:\n{text}");
        assert!(
            text.contains(".s_axis_tdata(data_in_TDATA)"),
            "got:\n{text}"
        );
        assert!(
            text.contains(".m_stream_dout(data_in_dout)"),
            "got:\n{text}"
        );
    }

    #[test]
    fn axis_output_adapter() {
        let text = adapter("data_out", 64, false);
        assert!(text.contains("stream_to_axis_adapter #("));
        assert!(text.contains(".DATA_WIDTH(64)"), "got:\n{text}");
        assert!(text.contains(".s_stream_din(data_out_din)"), "got:\n{text}");
        assert!(
            text.contains(".m_axis_tlast(data_out_TLAST)"),
            "got:\n{text}"
        );
    }

    #[test]
    fn fifo_width_topology_fallback_uses_bound_wire_width() {
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper",
                    "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [],
                    "tasks": {
                        "consumer": [{"args": {
                            "narrow_in": {"arg": "narrow_fifo", "cat": "istream"},
                            "wide_in[0]": {"arg": "wide_fifo", "cat": "istream"}
                        }}],
                        "producer": [{"args": {
                            "narrow": {"arg": "narrow_fifo", "cat": "ostream"},
                            "wide[0]": {"arg": "wide_fifo", "cat": "ostream"}
                        }}]
                    },
                    "fifos": {
                        "narrow_fifo": {
                            "depth": 2,
                            "produced_by": ["producer", 0],
                            "consumed_by": ["consumer", 0]
                        },
                        "wide_fifo": {
                            "depth": 2,
                            "produced_by": ["producer", 0],
                            "consumed_by": ["consumer", 0]
                        }
                    }
                },
                "consumer": {
                    "readable_name": "consumer",
                    "level": "lower",
                    "srcs": ["consumer.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "istream", "name": "narrow_in", "type": "uint8_t", "width": 8},
                        {"cat": "istreams", "name": "wide_in", "type": "uint32_t", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                },
                "producer": {
                    "readable_name": "producer",
                    "level": "lower",
                    "srcs": ["producer.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "ostream", "name": "narrow", "type": "uint8_t", "width": 8},
                        {"cat": "ostreams", "name": "wide", "type": "uint64_t", "width": 64},
                        {"cat": "ostream", "name": "wide[0]", "type": "uint32_t", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let mut state = TopologyWithRtl::new(program);

        let design = &state.design;
        let top = &design.tasks["top"];
        let fifos = design.fifo_bindings(top);
        let narrow = fifos["narrow_fifo"].producer.unwrap();
        let wide = fifos["wide_fifo"].producer.unwrap();
        assert_eq!(
            resolve_fifo_width(&state.module_map, &narrow, "narrow_fifo").unwrap(),
            9
        );
        assert_eq!(
            resolve_fifo_width(&state.module_map, &wide, "wide_fifo").unwrap(),
            33
        );

        state.module_map.insert(
            "producer".into(),
            MutableModule::from_parsed(
                tapa_rtl::VerilogModule::parse(
                    "module producer #(parameter WIDTH = 17) \
                     (output wire [WIDTH - 1:0] narrow_s_din, output wire [2 * WIDTH - 1:0] wide_0_s_din); endmodule",
                )
                .unwrap(),
            ),
        );
        assert_eq!(
            resolve_fifo_width(&state.module_map, &narrow, "narrow_fifo").unwrap(),
            17,
            "a known child pin width takes precedence over the logical element"
        );
        assert_eq!(
            resolve_fifo_width(&state.module_map, &wide, "wide_fifo").unwrap(),
            33,
            "an opaque RTL width must fall back to the bound topology port"
        );
    }

    #[test]
    fn crossing_body_count_comes_from_xdc_region_list() {
        let route = tapa_ir::PipelineRoute {
            channel: RoutedChannel::Stream {
                fifo: "data_q".to_string(),
            },
            route: vec![(0, 0), (0, 1)],
            scheme: tapa_ir::PipelineScheme::Double,
            reg_regions: vec![(0, 0), (0, 1)],
        };
        assert_eq!(
            super::super::handshake_level(&route, 16, || "data_q".into()).unwrap(),
            2
        );
    }

    #[test]
    fn fifo_width_unresolved_is_an_error() {
        // The producer task exposes no stream port and has no attached RTL, so
        // neither resolution path yields a width. This must fail rather than
        // silently default to 32.
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper", "srcs": ["top.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
                    "ports": [],
                    "tasks": {
                        "producer": [{"args": {"mem": {"arg": "orphan_fifo", "cat": "mmap"}}}]
                    },
                    "fifos": {
                        "orphan_fifo": {
                            "depth": 2,
                            "produced_by": ["producer", 0],
                            "consumed_by": ["consumer", 0]
                        }
                    }
                },
                "producer": {
                    "readable_name": "producer",
                    "level": "lower", "srcs": ["producer.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
                    "ports": [{"cat": "mmap", "name": "mem", "type": "float*", "width": 32}],
                    "tasks": {}, "fifos": {}
                }
            }
        }));
        let state = TopologyWithRtl::new(program);
        let top = &state.design.tasks["top"];
        let producer = state.design.fifo_bindings(top)["orphan_fifo"]
            .producer
            .unwrap();
        let err = resolve_fifo_width(&state.module_map, &producer, "orphan_fifo")
            .expect_err("mmap-only producer has no stream width");
        assert!(
            matches!(err, CodegenError::FifoWidthUnresolved(ref f) if f == "orphan_fifo"),
            "expected FifoWidthUnresolved(orphan_fifo), got {err:?}"
        );
    }
}
