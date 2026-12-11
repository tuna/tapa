//! FIFO instantiation and connection.

use std::collections::BTreeMap;

use crate::error::CodegenError;
use crate::rtl_state::routing_id_bits;
use crate::state::views::{DesignView, ModuleTable};
use tapa_ir::interconnect::EndpointRole;
use tapa_ir::{
    floorplanned_fifo_storage_depth, FloorplanResult, InterconnectDefinition, RoutedChannel, Target,
};

use super::frames::{
    build_frame_channel_instance, declare_frame_channel_wires, frame_channel, join_streams,
    FrameChannel,
};
use tapa_protocol::{
    stream_port_direction, PortDir, FIFO_READ_PORTS, FIFO_WRITE_PORTS, HANDSHAKE_CLK,
    HANDSHAKE_RST, ISTREAM_SUFFIXES, OSTREAM_SUFFIXES, STREAM_DATA_SUFFIXES,
};
use tapa_rtl::builder::{ContinuousAssign, Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;

/// The `ADDR_WIDTH` a FIFO of `depth` entries needs: `ceil(log2(depth))`, min 1.
fn fifo_addr_width(depth: u32) -> u64 {
    u64::from(routing_id_bits(depth).max(1))
}

/// The Body-cell count if `fifo_name` has a floorplanned cross-slot route.
///
/// `reg_regions` is the authoritative per-cell handoff to XDC emission. Using
/// its length here guarantees the generated Body hierarchy and its placement
/// constraints cannot silently disagree.
fn stream_crossing_body_level(floorplan: Option<&FloorplanResult>, fifo_name: &str) -> Option<u32> {
    floorplan?
        .routes
        .iter()
        .find_map(|route| match &route.channel {
            RoutedChannel::Stream { fifo } if fifo == fifo_name => {
                Some(u32::try_from(route.reg_regions.len()).unwrap_or(u32::MAX))
            }
            RoutedChannel::Stream { .. }
            | RoutedChannel::Axi { .. }
            | RoutedChannel::Control { .. } => None,
        })
}

/// The 10 `clk`/`reset`/`if_*` port connections a FIFO-compatible storage
/// instance takes. The connection side uses stream-suffix naming —
/// `{name}_dout`, `{name}_read`, … — matching how children and `connect_fifos`
/// declare wires.
fn fifo_port_args(name: &str, rst: Expr) -> Vec<PortArg> {
    let mut ports = vec![
        PortArg::new("clk", Expr::ident(HANDSHAKE_CLK)),
        PortArg::new("reset", rst),
    ];
    // `if_*` module ports strip the `if` prefix to name the wire; the `_ce`
    // enables are tied high.
    for port_name in FIFO_READ_PORTS.iter().chain(FIFO_WRITE_PORTS) {
        let wire_suffix = port_name.strip_prefix("if").unwrap_or(port_name);
        let expr = if *port_name == "if_read_ce" || *port_name == "if_write_ce" {
            Expr::lit("1'b1")
        } else {
            Expr::ident(format!("{name}{wire_suffix}"))
        };
        ports.push(PortArg::new(*port_name, expr));
    }
    ports
}

/// Build a FIFO module instance with WIDTH and DEPTH parameters.
fn build_fifo_instance(name: &str, rst: Expr, width: Expr, depth: u32) -> ModuleInstance {
    let name = sanitize_array_name(name);
    ModuleInstance::new("fifo", format!("{name}_fifo"))
        .with_params(vec![
            ParamArg::new("DATA_WIDTH", width),
            ParamArg::new("ADDR_WIDTH", Expr::int(fifo_addr_width(depth))),
            ParamArg::new("DEPTH", Expr::int(u64::from(depth))),
        ])
        .with_ports(fifo_port_args(&name, rst))
}

/// Build a shallow FIFO whose producer-facing ready path is registered.
///
/// The enlarged almost-full storage absorbs the one cycle of ready feedback
/// without reducing the FIFO's requested logical capacity.
fn build_registered_ready_fifo_instance(
    name: &str,
    rst: Expr,
    width: Expr,
    logical_depth: u32,
) -> ModuleInstance {
    let name = sanitize_array_name(name);
    let storage_depth = floorplanned_fifo_storage_depth(logical_depth);
    ModuleInstance::new("fifo_almost_full", format!("{name}_fifo"))
        .with_params(vec![
            ParamArg::new("DATA_WIDTH", width),
            ParamArg::new("ADDR_WIDTH", Expr::int(fifo_addr_width(storage_depth))),
            ParamArg::new("DEPTH", Expr::int(u64::from(storage_depth))),
            ParamArg::new("GRACE_PERIOD", Expr::int(1)),
        ])
        .with_ports(fifo_port_args(&name, rst))
}

/// Build Head/Body/Tail storage for a cross-slot stream.
///
/// `BODY_LEVEL=0` retains a registered Head ready path
/// and the Tail FIFO, which makes adjacent Single and Single-H/Double-V
/// crossings both timing-safe and lossless.
fn build_hs_pipeline_instance(
    name: &str,
    rst: Expr,
    width: Expr,
    depth: u32,
    body_level: u32,
) -> ModuleInstance {
    let name = sanitize_array_name(name);
    ModuleInstance::new("tapa_hs_pipeline", format!("{name}_fifo"))
        .with_params(vec![
            ParamArg::new("DATA_WIDTH", width),
            ParamArg::new("DEPTH", Expr::int(u64::from(depth))),
            ParamArg::new("BODY_LEVEL", Expr::int(u64::from(body_level))),
        ])
        .with_ports(fifo_port_args(&name, rst))
}

/// Build the storage for one internal stream.
fn build_internal_fifo_instance(
    name: &str,
    rst: Expr,
    width: Expr,
    depth: u32,
    floorplanned: bool,
    crossing_level: Option<u32>,
) -> ModuleInstance {
    match crossing_level {
        Some(level) => build_hs_pipeline_instance(name, rst, width, depth, level),
        None if floorplanned && floorplanned_fifo_storage_depth(depth) != depth => {
            build_registered_ready_fifo_instance(name, rst, width, depth)
        }
        None => build_fifo_instance(name, rst, width, depth),
    }
}

/// Build an AXIS-to-stream or stream-to-AXIS adapter instance.
///
/// `is_input`: true for `axis_to_stream_adapter`, false for `stream_to_axis_adapter`.
fn build_axis_adapter(fifo_name: &str, data_width: u32, is_input: bool) -> ModuleInstance {
    let fifo_name = sanitize_array_name(fifo_name);
    let module_name = if is_input {
        "axis_to_stream_adapter"
    } else {
        "stream_to_axis_adapter"
    };
    let instance_name = format!("tapa_axis_{fifo_name}");

    let mut ports = vec![
        PortArg::new("clk", Expr::ident(HANDSHAKE_CLK)),
        PortArg::new("reset", Expr::ident(HANDSHAKE_RST)),
    ];

    if is_input {
        ports.extend([
            PortArg::new("s_axis_tdata", Expr::ident(format!("{fifo_name}_TDATA"))),
            PortArg::new("s_axis_tvalid", Expr::ident(format!("{fifo_name}_TVALID"))),
            PortArg::new("s_axis_tready", Expr::ident(format!("{fifo_name}_TREADY"))),
            PortArg::new("s_axis_tlast", Expr::ident(format!("{fifo_name}_TLAST"))),
            PortArg::new("m_stream_dout", Expr::ident(format!("{fifo_name}_dout"))),
            PortArg::new(
                "m_stream_empty_n",
                Expr::ident(format!("{fifo_name}_empty_n")),
            ),
            PortArg::new("m_stream_read", Expr::ident(format!("{fifo_name}_read"))),
        ]);
    } else {
        ports.extend([
            PortArg::new("s_stream_din", Expr::ident(format!("{fifo_name}_din"))),
            PortArg::new(
                "s_stream_full_n",
                Expr::ident(format!("{fifo_name}_full_n")),
            ),
            PortArg::new("s_stream_write", Expr::ident(format!("{fifo_name}_write"))),
            PortArg::new("m_axis_tdata", Expr::ident(format!("{fifo_name}_TDATA"))),
            PortArg::new("m_axis_tvalid", Expr::ident(format!("{fifo_name}_TVALID"))),
            PortArg::new("m_axis_tready", Expr::ident(format!("{fifo_name}_TREADY"))),
            PortArg::new("m_axis_tlast", Expr::ident(format!("{fifo_name}_TLAST"))),
        ]);
    }

    ModuleInstance::new(module_name, instance_name)
        .with_params(vec![ParamArg::new(
            "DATA_WIDTH",
            Expr::int(u64::from(data_width)),
        )])
        .with_ports(ports)
}

/// A lone 32-bit word without TLAST waits in the AI Engine interface's
/// 32-to-64-bit upsizer for a second one, in either direction. AI Engine
/// streams carry no end-of-transmission token, so every beat of the PLIO
/// `name` into the AI Engine asserts TLAST and the `adapter`'s own TLAST
/// goes unused.
fn assert_tlast_toward_aie(mm: &mut MutableModule, adapter: &mut ModuleInstance, name: &str) {
    let unused = format!("{name}_eot_unused");
    for port in &mut adapter.ports {
        if port.port_name == "m_axis_tlast" {
            port.connection = Expr::ident(&unused);
        }
    }
    let _ = mm.add_signal(tapa_rtl::mutation::wire(&unused));
    mm.add_assign(ContinuousAssign::new(
        Expr::ident(format!("{name}_TLAST")),
        Expr::lit("1'b1"),
    ));
}

/// Every element an AI Engine task writes toward the PL ends with TLAST (see
/// `assert_tlast_toward_aie`), which is no end-of-transmission token: the
/// `adapter` from the AI Engine reads none.
fn ignore_tlast_from_aie(adapter: &mut ModuleInstance) {
    for port in &mut adapter.ports {
        if port.port_name == "s_axis_tlast" {
            port.connection = Expr::lit("1'b0");
        }
    }
}

/// The AXIS ports of the PLIO `name`, `width` bits, in the top `mm`, and its
/// adapter onto a stream of the same name: `{name}_dout/_empty_n/_read`
/// from the AI Engine, `{name}_din/_full_n/_write` toward it.
pub(super) fn add_plio_adapter(mm: &mut MutableModule, name: &str, width: u32, from_aie: bool) {
    let name = sanitize_array_name(name);
    let suffixes = if from_aie {
        ISTREAM_SUFFIXES
    } else {
        OSTREAM_SUFFIXES
    };
    declare_stream_wires(
        mm,
        &name,
        tapa_protocol::stream_data_wire_width(width),
        suffixes,
    );
    add_axis_adapter(mm, &name, width, from_aie, true);
}

/// A PLIO has no corresponding HLS port. Supply its AXIS pins and
/// translate between the two conventions for TLAST.
fn add_axis_adapter(mm: &mut MutableModule, name: &str, width: u32, input: bool, plio: bool) {
    let mut adapter = build_axis_adapter(name, width, input);
    if plio {
        add_plio_axis_ports(mm, name, width, input);
        if input {
            ignore_tlast_from_aie(&mut adapter);
        } else {
            assert_tlast_toward_aie(mm, &mut adapter, name);
        }
    }
    mm.add_instance(adapter);
}

/// The AXIS ports of a top-level stream wired to an AI Engine PLIO; the
/// kernel reads the stream when `is_input`.
fn add_plio_axis_ports(mm: &mut MutableModule, fifo_name: &str, width: u32, is_input: bool) {
    use tapa_rtl::mutation::{simple_port, wide_port};
    use tapa_rtl::port::Direction::{Input, Output};
    let base = sanitize_array_name(fifo_name);
    let (data, ready) = if is_input {
        (Input, Output)
    } else {
        (Output, Input)
    };
    let msb = (width - 1).to_string();
    for port in [
        wide_port(format!("{base}_TDATA"), data, &msb, "0"),
        simple_port(format!("{base}_TVALID"), data),
        simple_port(format!("{base}_TREADY"), ready),
        simple_port(format!("{base}_TLAST"), data),
    ] {
        let _ = mm.add_port(port);
    }
}

/// Storage chosen for each FIFO in the parent. Wiring and ring movers
/// consume that same choice, including widths derived from child RTL.
pub(super) enum Channel {
    Frame { channel: FrameChannel, split: bool },
    Buffered { wire_width: u32 },
    Ring { element_width: u32 },
    External,
}

pub(super) type Channels<'a> = BTreeMap<&'a str, (&'a InterconnectDefinition, Channel)>;

/// Instantiate the storage before any external interface adapters.
pub(super) fn instantiate_fifos<'a>(
    design: DesignView<'a>,
    modules: &mut ModuleTable<'_>,
    task_name: &str,
) -> Result<Channels<'a>, CodegenError> {
    let graph = design.design();
    let task = &graph.tasks[task_name];
    let mut channels = Channels::new();
    for (name, fifo) in &task.fifos {
        let add_fifo = |modules: &mut ModuleTable<'_>, width: u32, depth, level| {
            if let Some(mm) = modules.get_mut(task_name) {
                mm.add_instance(build_internal_fifo_instance(
                    name,
                    Expr::ident(HANDSHAKE_RST),
                    Expr::int(u64::from(width)),
                    depth,
                    design.floorplan().is_some(),
                    level,
                ));
            }
        };
        let crossing = || stream_crossing_body_level(design.floorplan(), name);
        let channel = if let Some(channel) = frame_channel(graph, modules, task, name, fifo)? {
            let level = crossing();
            if let Some(mm) = modules.get_mut(task_name) {
                for part in channel.parts(level.is_some()) {
                    mm.add_instance(build_frame_channel_instance(name, &channel, part));
                }
                if let Some(level) = level {
                    mm.add_instance(build_hs_pipeline_instance(
                        name,
                        Expr::ident(HANDSHAKE_RST),
                        Expr::int(u64::from(channel.copy_width())),
                        tapa_ir::FrameChannel::COPY_DEPTH,
                        level,
                    ));
                }
            }
            Channel::Frame {
                channel,
                split: level.is_some(),
            }
        } else if let Some(port) = task
            .port(name)
            .filter(|p| task_name == graph.top && p.ring.is_some())
        {
            // The ring mover supplies the other end of this ordinary FIFO.
            add_fifo(
                modules,
                tapa_protocol::stream_data_wire_width(port.width),
                super::rings::RING_FIFO_DEPTH,
                None,
            );
            Channel::Ring {
                element_width: port.width,
            }
        } else if let Some(depth) = fifo.depth {
            let producer = graph
                .fifo_endpoint(task, name, EndpointRole::Producer)
                .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.clone()))?;
            let wire_width = resolve_fifo_width(modules, &producer, name)?;
            add_fifo(modules, wire_width, depth, crossing());
            Channel::Buffered { wire_width }
        } else {
            Channel::External
        };
        channels.insert(name.as_str(), (fifo, channel));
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
    modules: &ModuleTable<'_>,
    producer: &tapa_ir::FifoEndpoint<'_>,
    fifo_name: &str,
) -> Result<u32, CodegenError> {
    // Check attached RTL module for producer port width
    if let Some(mm) = modules.get(&producer.reference.0) {
        if let Some(binding) = producer.binding {
            let port_name = binding.port_name;
            for suffix in ["_din", "_dout"] {
                if let Some(port) = mm.inner.get_port_of(port_name, suffix) {
                    if let Some(width) = port.bit_width() {
                        return Ok(width);
                    }
                }
            }
        } else {
            // Incomplete external topology may not identify the logical port;
            // use the first matching stream signal as a best-effort width.
            for port in &mm.inner.ports {
                if STREAM_DATA_SUFFIXES
                    .iter()
                    .any(|suffix| port.name.ends_with(suffix))
                {
                    if let Some(width) = port.bit_width() {
                        return Ok(width);
                    }
                }
            }
        }
    }
    // Otherwise use the topology port definitions for the producer task.
    if let Some(task) = producer.task {
        if let Some(binding) = producer.binding {
            if let Some(port) = binding.port.filter(|port| port.cat.is_output_stream()) {
                return Ok(tapa_protocol::stream_data_wire_width(port.width));
            }
        }
        for port in &task.ports {
            if port.cat.is_output_stream() {
                return Ok(tapa_protocol::stream_data_wire_width(port.width));
            }
        }
    }
    Err(CodegenError::FifoWidthUnresolved(fifo_name.to_owned()))
}

/// Declare one side of an element stream. Only its data includes the
/// payload and the end-of-transmission bit.
pub(super) fn declare_stream_wires(
    mm: &mut MutableModule,
    name: &str,
    width: u32,
    suffixes: &[&str],
) {
    for suffix in suffixes {
        let bits = if STREAM_DATA_SUFFIXES.contains(suffix) {
            width
        } else {
            1
        };
        let _ = mm.add_signal(super::width_wire(&format!("{name}{suffix}"), bits));
    }
}

/// Connect internal wires and bind the element side of external streams.
pub(super) fn connect_fifos(
    design: DesignView<'_>,
    modules: &mut ModuleTable<'_>,
    task_name: &str,
    channels: &Channels<'_>,
) -> Result<(), CodegenError> {
    let graph = design.design();
    let task = &graph.tasks[task_name];
    let top = task_name == graph.top;
    let axis = top && matches!(graph.target, Target::XilinxVitis | Target::XilinxSlash);
    for (&name, (fifo, channel)) in channels {
        let input = fifo.consumed_by.is_some();
        let base = sanitize_array_name(name);
        let width = match channel {
            Channel::Buffered { wire_width } => input.then_some(*wire_width),
            Channel::Ring { element_width } => {
                Some(tapa_protocol::stream_data_wire_width(*element_width))
            }
            Channel::Frame { channel, split } => {
                if let Some(mm) = modules.get_mut(task_name) {
                    declare_frame_channel_wires(mm, name, channel, *split);
                }
                None
            }
            Channel::External => None,
        };
        if let Some(width) = width {
            if let Some(mm) = modules.get_mut(task_name) {
                declare_stream_wires(mm, &base, width, ISTREAM_SUFFIXES);
                declare_stream_wires(mm, &base, width, OSTREAM_SUFFIXES);
            }
            continue;
        }
        if fifo.depth.is_some() {
            continue;
        }
        let port = task
            .port(name)
            .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
        if top && port.ring.is_some() {
            continue;
        }
        let Some(mm) = modules.get_mut(task_name) else {
            continue;
        };
        connect_external(mm, name, &base, port.width, input);
        if axis {
            add_axis_adapter(mm, &base, port.width, input, port.aie_plio.is_some());
            let keep = format!("{base}_TKEEP");
            if !input && mm.inner.find_port(&keep).is_some() {
                let keep_width = (tapa_protocol::axis_data_width(port.width) / 8).max(1);
                mm.add_assign(ContinuousAssign::new(
                    Expr::ident(keep),
                    Expr::lit(format!("{keep_width}'b{}", "1".repeat(keep_width as usize))),
                ));
            }
        }
        if matches!(channel, Channel::Frame { .. }) {
            join_streams(mm, &base, &base);
        }
    }
    Ok(())
}

/// Bridge canonical FIFO wire names to the spelling used in this HLS header.
fn connect_external(mm: &mut MutableModule, name: &str, base: &str, width: u32, input: bool) {
    let suffixes = if input {
        ISTREAM_SUFFIXES
    } else {
        OSTREAM_SUFFIXES
    };
    declare_stream_wires(
        mm,
        base,
        tapa_protocol::stream_data_wire_width(width),
        suffixes,
    );
    for suffix in suffixes {
        let canonical = format!("{base}{suffix}");
        let Some(port) = mm.inner.get_port_of(name, suffix) else {
            continue;
        };
        if port.name == canonical {
            continue;
        }
        let parent = Expr::ident(&port.name);
        let internal = Expr::ident(canonical);
        mm.add_assign(if stream_port_direction(suffix) == Some(PortDir::Input) {
            ContinuousAssign::new(internal, parent)
        } else {
            ContinuousAssign::new(parent, internal)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::TopologyWithRtl;
    use std::collections::BTreeMap;
    use tapa_rtl::mutation::MutableModule;

    /// Resolve a FIFO width through the same views the pass receives.
    fn fifo_width(
        module_map: &mut BTreeMap<String, MutableModule>,
        producer: &tapa_ir::FifoEndpoint<'_>,
        fifo_name: &str,
    ) -> Result<u32, CodegenError> {
        resolve_fifo_width(&ModuleTable::new(module_map), producer, fifo_name)
    }

    #[test]
    fn fifo_instance_has_params() {
        let inst = build_fifo_instance("data_q", Expr::ident("ap_rst"), Expr::int(32), 16);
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
        let inst = build_fifo_instance("deep_q", Expr::ident("ap_rst"), Expr::int(65), 4096);
        let text = inst.to_string();
        assert!(text.contains(".ADDR_WIDTH(12)"), "got:\n{text}");
        assert!(text.contains(".DEPTH(4096)"), "got:\n{text}");
    }

    #[test]
    fn zero_body_crossing_uses_head_and_tail_pipeline() {
        let inst = build_internal_fifo_instance(
            "data_q",
            Expr::ident("ap_rst"),
            Expr::int(32),
            16,
            true,
            Some(0),
        );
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
        let inst = build_internal_fifo_instance(
            "data_q",
            Expr::ident("ap_rst"),
            Expr::int(32),
            16,
            true,
            Some(2),
        );
        assert_eq!(inst.module_name, "tapa_hs_pipeline");
        assert!(inst
            .params
            .iter()
            .any(|param| param.param_name == "BODY_LEVEL" && param.value == Expr::int(2)));
    }

    #[test]
    fn floorplanned_shallow_colocated_fifo_registers_ready_without_data_pipeline() {
        let inst = build_internal_fifo_instance(
            "data_q",
            Expr::ident("ap_rst"),
            Expr::int(33),
            16,
            true,
            None,
        );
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
            build_internal_fifo_instance(
                "data_q",
                Expr::ident("ap_rst"),
                Expr::int(33),
                depth,
                floorplanned,
                crossing_level,
            )
        };

        assert_eq!(build(64, true, None).module_name, "fifo_almost_full");
        assert_eq!(build(65, true, None).module_name, "fifo");
        assert_eq!(build(16, false, None).module_name, "fifo");
        assert_eq!(build(16, true, Some(0)).module_name, "tapa_hs_pipeline");
    }

    #[test]
    fn fifo_instance_sanitizes_indexed_names() {
        let inst = build_fifo_instance("qs[24]_Network", Expr::ident("ap_rst"), Expr::int(32), 16);
        let text = inst.to_string();
        assert!(text.contains("qs_24_Network_fifo"), "got:\n{text}");
        assert!(
            text.contains(".if_dout(qs_24_Network_dout)"),
            "got:\n{text}"
        );
        assert!(!text.contains("qs[24]"), "got:\n{text}");
    }

    #[test]
    fn axis_input_adapter() {
        let inst = build_axis_adapter("data_in", 32, true);
        assert_eq!(inst.module_name, "axis_to_stream_adapter");
        let text = inst.to_string();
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
        let inst = build_axis_adapter("data_out", 64, false);
        assert_eq!(inst.module_name, "stream_to_axis_adapter");
        let text = inst.to_string();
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
        let narrow = design
            .fifo_endpoint(top, "narrow_fifo", EndpointRole::Producer)
            .unwrap();
        let wide = design
            .fifo_endpoint(top, "wide_fifo", EndpointRole::Producer)
            .unwrap();
        assert_eq!(
            fifo_width(&mut state.module_map, &narrow, "narrow_fifo").unwrap(),
            9
        );
        assert_eq!(
            fifo_width(&mut state.module_map, &wide, "wide_fifo").unwrap(),
            33
        );

        state.module_map.insert(
            "producer".into(),
            MutableModule::from_parsed(
                tapa_rtl::VerilogModule::parse(
                    "module producer #(parameter WIDTH = 32) \
                     (output wire [WIDTH:0] wide_0_s_din); endmodule",
                )
                .unwrap(),
            ),
        );
        assert_eq!(
            fifo_width(&mut state.module_map, &wide, "wide_fifo").unwrap(),
            33,
            "symbolic RTL width must fall back to the bound topology port"
        );
    }

    #[test]
    fn crossing_body_count_comes_from_xdc_region_list() {
        use std::collections::BTreeMap;
        use tapa_ir::{PipelineRoute, PipelineScheme};

        let floorplan = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: BTreeMap::new(),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "data_q".to_string(),
                },
                route: vec!["SLOT_X0Y0".to_string(), "SLOT_X0Y1".to_string()],
                scheme: PipelineScheme::Double,
                reg_regions: vec!["SLOT_X0Y0".to_string(), "SLOT_X0Y1".to_string()],
            }],
            slot_usage: BTreeMap::new(),
        };
        assert_eq!(
            stream_crossing_body_level(Some(&floorplan), "data_q"),
            Some(2)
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
        let mut state = TopologyWithRtl::new(program);
        let top = &state.design.tasks["top"];
        let producer = state
            .design
            .fifo_endpoint(top, "orphan_fifo", EndpointRole::Producer)
            .unwrap();
        let err = fifo_width(&mut state.module_map, &producer, "orphan_fifo")
            .expect_err("mmap-only producer has no stream width");
        assert!(
            matches!(err, CodegenError::FifoWidthUnresolved(ref f) if f == "orphan_fifo"),
            "expected FifoWidthUnresolved(orphan_fifo), got {err:?}"
        );
    }
}
