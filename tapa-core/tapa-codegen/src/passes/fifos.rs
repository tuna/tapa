//! FIFO instantiation and connection.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use crate::error::CodegenError;
use crate::rtl_state::routing_id_bits;
#[cfg(test)]
use crate::rtl_state::TopologyWithRtl;
use crate::state::{Interfaces, ModulePorts};
use tapa_ir::{floorplanned_fifo_storage_depth, FifoBindings, FloorplanResult, RoutedChannel};

use super::frames::{frame_channel, frame_widths, instantiate_frame_channel, join_streams};
use super::rings::{RingChannel, RING_FIFO_DEPTH};
use tapa_ir::port::rtl_array_name;
use tapa_protocol::{
    stream_ports, stream_signals, PortDir, StreamPort, ISTREAM_PORTS, OSTREAM_PORTS,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::identifier;
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::{
    Direction::{Input, Output},
    Port, Width,
};

/// Check the physical top's routes against its resolved stream bindings.
/// A split frame channel pipelines its copy stream between the two halves.
fn stream_crossings<'a>(
    streams: &super::StreamBindings<'_>,
    floorplan: Option<&'a FloorplanResult>,
) -> Result<BTreeMap<&'a str, u32>, CodegenError> {
    let mut levels = BTreeMap::new();
    for route in floorplan.into_iter().flat_map(|f| &f.routes) {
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
        if levels.insert(fifo.as_str(), level).is_some() {
            return Err(super::invalid_floorplan(format!(
                "stream `{fifo}` has more than one route"
            )));
        }
    }
    Ok(levels)
}

/// Connect a whole FIFO interface. An inactive ring mover ties its
/// inputs low and leaves its outputs open.
pub(super) fn stream_side<'a>(
    prefix: &'a str,
    writes: bool,
    stream: Option<&'a str>,
) -> impl Iterator<Item = PortArg> + 'a {
    stream_signals(prefix, stream_ports(writes)).map(move |(port, pin)| match stream {
        Some(base) => PortArg::signal(port, format!("{base}{}", pin.suffix)),
        None => PortArg::new(port, super::idle_stream_pin(pin, PortDir::Input)),
    })
}

/// Storage variants share the stream’s data width, pins and instance name.
/// A crossing always has Head and Tail, even at body level zero. A shallow
/// co-located FIFO needs extra space for the cycle of ready feedback.
fn build_fifo_instance(
    (name, private): (&str, Option<&str>),
    width: u32,
    depth: u32,
    floorplanned: bool,
    crossing: Option<u32>,
) -> ModuleInstance {
    let name = rtl_array_name(name);
    let instance = format!("{name}_fifo");
    let mut fifo = if let Some(level) = crossing {
        super::pipeline(instance, width, depth, level)
    } else {
        let storage = if floorplanned {
            floorplanned_fifo_storage_depth(depth)
        } else {
            depth
        };
        let mut params = vec![
            ParamArg::int("DATA_WIDTH", width),
            ParamArg::int("ADDR_WIDTH", routing_id_bits(storage).max(1)),
            ParamArg::int("DEPTH", storage),
        ];
        let module = if storage == depth {
            "fifo"
        } else {
            params.push(ParamArg::int("GRACE_PERIOD", 1u32));
            "fifo_almost_full"
        };
        super::clocked(module, instance, "reset").with_params(params)
    };
    let stream = private.unwrap_or(&name);
    for (writes, enable) in [(false, "if_read_ce"), (true, "if_write_ce")] {
        fifo.ports.extend(stream_side("if", writes, Some(stream)));
        fifo.ports.push(PortArg::new(enable, Expr::lit("1'b1")));
    }
    fifo
}

/// A ring PLIO has no HLS declarations. Supply both sides of its adapter.
pub(super) fn add_plio_adapter<'a>(
    mm: &mut Declarations<'_>,
    source: &ModulePorts<'_>,
    name: &'a str,
    wires: &'a super::WireNames,
) -> Result<&'a str, CodegenError> {
    let port = source
        .declaration(name)
        .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
    let input = port.cat.is_input_stream();
    let stream = wires.streams.get(name).map_or(name, |p| p.stream.as_str());
    let width = crate::stream_wire_width(name, port.width)?;
    for (wire, bits) in stream_wires(stream, width, stream_ports(!input)) {
        mm.require_wire(wire, bits)?;
    }
    let beat = port.plio_axis_width();
    let adapter = axis_adapter(mm, (name, stream), port.width, input, beat)?;
    mm.add_instance(adapter);
    Ok(stream)
}

/// Check existing HLS pins and supply the missing PLIO pins in connection
/// order. The adapter's FIFO carries payload bits plus end-of-transmission.
fn axis_adapter(
    mm: &mut Declarations<'_>,
    (name, stream_base): (&str, &str),
    width: u32,
    input: bool,
    plio_beat: Option<u32>,
) -> Result<ModuleInstance, CodegenError> {
    let plio = plio_beat.is_some();
    let (module, axis_side, stream_prefix, data, ready) = if input {
        ("axis_to_stream_adapter", "s", "m_stream", Input, Output)
    } else {
        ("stream_to_axis_adapter", "m", "s_stream", Output, Input)
    };
    let axis_width = plio_beat
        .or_else(|| tapa_protocol::axis_data_width(width))
        .ok_or_else(|| CodegenError::StreamWidthOverflow {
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
        if plio || mm.has_port(&wire) {
            mm.require_port(Port::new(&wire, direction, Width::bits(bits)))?;
        }
        // Incoming PLIO TLAST ends an element, never the stream.
        let value = if plio && input && suffix == "TLAST" {
            Expr::lit("1'b0")
        } else {
            Expr::ident(wire)
        };
        let pin = format!("{axis_side}_axis_{}", suffix.to_ascii_lowercase());
        axis.push(PortArg::new(pin, value));
    }
    // Every byte of a PLIO beat belongs to the element, including at TLAST.
    let keep = format!("{name}_TKEEP");
    if !input && (plio || mm.has_port(&keep)) {
        let bytes = (axis_width / u8::BITS).max(1);
        mm.require_port(Port::new(&keep, Output, Width::bits(bytes)))?;
        mm.drive(
            keep,
            Expr::lit(format!("{bytes}'b{}", "1".repeat(bytes as usize))),
        );
    }
    let stream = stream_signals(stream_prefix, stream_ports(!input)).map(|(name, pin)| {
        let signal = Expr::ident(format!("{stream_base}{}", pin.suffix));
        // Mark every outgoing PLIO element in the adapter FIFO so TLAST
        // fires on its final beat. Earlier TLAST halts a 128-bit core read.
        let value = if plio && !input && pin.is_data {
            let data = super::bit_range(signal, width - 1, 0);
            Expr::concat(vec![Expr::lit("1'b1"), data])
        } else {
            signal
        };
        PortArg::new(name, value)
    });
    let mut params = vec![ParamArg::int("DATA_WIDTH", width)];
    if axis_width < width {
        params.push(ParamArg::int("AXIS_WIDTH", axis_width));
    }
    let adapter = format!("{stream_base}_axis");
    let mut adapter = super::clocked(module, adapter, "reset").with_params(params);
    if input {
        adapter.ports.extend(axis);
        adapter.ports.extend(stream);
    } else {
        adapter.ports.extend(stream);
        adapter.ports.extend(axis);
    }
    Ok(adapter)
}

/// Resolve each FIFO once for its storage, wires and external connections.
/// Only a ring mover needs the element width after this pass. Keep external
/// adapters after all storage instances in the emitted module.
pub(super) fn instantiate_fifos<'a>(
    modules: &'a Interfaces<'_>,
    mut parent: Option<&mut Declarations<'_>>,
    (task_name, aliases): (&str, &super::WireNames),
    streams: super::StreamBindings<'a>,
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<BTreeMap<&'a str, RingChannel>, CodegenError> {
    let floorplanned = modules.floorplan.is_some();
    let mut rings = BTreeMap::new();
    let mut adapters = Vec::new();
    let mut wires = Vec::new();
    let mut ports = Vec::new();
    let mut claimed = HashSet::new();
    let crossings = stream_crossings(&streams, aliases.floorplan)?;
    let placed = if let Some(plan) = aliases.floorplan {
        let task = &modules.graph.tasks[task_name];
        plan.check_stream_placements(task, |name| crossings.contains_key(name))
            .map_err(|(_, reason)| super::invalid_floorplan(reason))?;
        let mut banks = task.frame_storage_aliases(&streams);
        // A sparse floorplan only fixes the banks it names.
        banks.retain(|_, base| plan.regions.contains_key(&format!("{base}_fifo")));
        if let Some(name) = banks.keys().find(|name| plan.regions.contains_key(*name)) {
            return Err(super::invalid_floorplan(format!(
                "frame bank `{name}` has both logical and physical placement keys"
            )));
        }
        banks
    } else {
        BTreeMap::new()
    };
    for (name, fifo) in streams {
        let local = modules.owns_fifo(task_name, fifo.definition);
        if !local && views(task_name, name).is_some() {
            // The original element pins have been replaced by the view.
            continue;
        }
        let level = crossings.get(name).copied();
        let ring = fifo.port.filter(|p| aliases.top && p.ring.is_some());
        let frame = frame_channel(modules, name, &fifo)?;
        let storage = if let Some(channel) = &frame {
            if ring.is_some() {
                rings.insert(name, RingChannel::Frame(channel.data_width));
            }
            // Only a split channel needs a FIFO between the frame banks.
            level.map(|_| (channel.copy_width, tapa_ir::FrameChannel::COPY_DEPTH, level))
        } else if let Some(port) = ring {
            rings.insert(name, RingChannel::Stream(port.width));
            Some((
                crate::stream_wire_width(name, port.width)?,
                RING_FIFO_DEPTH,
                None,
            ))
        } else if let Some(depth) = fifo.definition.depth {
            let producer = fifo
                .producer
                .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
            Some((resolve_fifo_width(modules, &producer, name)?, depth, level))
        } else {
            None
        };
        let external = fifo.definition.depth.is_none() && ring.is_none();
        let private = aliases.streams.get(name);
        if let Some(mm) = parent.as_deref_mut() {
            let alias = private.map(|p| p.stream.as_str());
            let owner = private
                .filter(|p| p.rename_storage)
                .map_or(name, |p| p.stream.as_str());
            let names = (placed.get(name).map_or(owner, String::as_str), alias);
            if let Some(channel) = &frame {
                instantiate_frame_channel(mm, &mut wires, names, channel, level.is_some());
            }
            if let Some((width, depth, level)) = storage {
                let storage = build_fifo_instance(names, width, depth, floorplanned, level);
                mm.add_instance(storage);
                if frame.is_none() && (fifo.consumer.is_some() || ring.is_some()) {
                    let base = rtl_array_name(alias.unwrap_or(name));
                    wires.extend(stream_wires(&base, width, ISTREAM_PORTS));
                    wires.extend(stream_wires(&base, width, OSTREAM_PORTS));
                }
            }
        }
        if external {
            adapters.extend(connect_external(
                parent.as_deref_mut().zip(modules.get(task_name)),
                &mut wires,
                (&mut ports, &mut claimed),
                (name, private),
                &fifo,
                local,
                aliases.axis,
            )?);
        }
    }
    if let Some(mm) = parent {
        // The wire's width is checked before the port's direction.
        for (name, width) in wires {
            mm.require_wire(name, width)?;
        }
        for port in ports {
            mm.require_port(port)?;
        }
        for adapter in adapters {
            mm.add_instance(adapter);
        }
    }
    Ok(rings)
}

impl Interfaces<'_> {
    /// Only the kernel owns a depthless FIFO. In a nested task the
    /// record identifies a forwarded port, as in hierarchy flattening.
    pub(super) fn owns_fifo(&self, owner: &str, fifo: &tapa_ir::InterconnectDefinition) -> bool {
        fifo.depth.is_some() || owner == self.graph.top
    }

    /// The emitted FIFO data width including the end-of-transmission bit.
    /// Fall back to the graph when no measured width is available.
    #[must_use]
    pub fn stream_data_width(&self, fifo: &FifoBindings<'_>) -> Option<u32> {
        // Generation replaces custom headers with shells built from the
        // graph. A custom frame writer takes precedence over a packed reader.
        let custom = |task: Option<&tapa_ir::Task>| {
            task.is_some_and(|task| task.synth == tapa_ir::SynthTarget::Ignore)
        };
        if fifo.frame.is_none_or(|frame| frame.producer_view)
            && custom(fifo.producer.and_then(|end| end.task))
        {
            return None;
        }
        if let Some(shape) = fifo.frame {
            let (width, _) = frame_widths(fifo, shape, |name| {
                self.get(name).filter(|module| !custom(module.task))
            });
            return tapa_protocol::stream_data_wire_width(width);
        }
        rtl_fifo_width(self, &fifo.producer?)
    }
}

/// Look up the producer's bound data pin on the parsed child RTL.
fn rtl_fifo_width(modules: &Interfaces<'_>, producer: &tapa_ir::FifoEndpoint<'_>) -> Option<u32> {
    let header = modules.get(&producer.reference.0)?;
    let data = [OSTREAM_PORTS, ISTREAM_PORTS].map(|[data, ..]| data.suffix);
    if let Some(binding) = producer.binding {
        data.into_iter().find_map(|suffix| {
            let pin = header.stream(binding.port_name, suffix, false)?;
            header.pin_width(&pin.name)
        })
    } else {
        // Incomplete external topology may lack a logical port. Use
        // the first stream data signal with a known width.
        header
            .bus_ports()
            .filter(|(name, _)| data.iter().any(|suffix| name.ends_with(suffix)))
            .find_map(|(_, pin)| pin.bit_width_with_parameters(&header.module.parameters))
    }
}

/// Fall back to the producer task's declared stream width.
fn resolve_fifo_width(
    modules: &Interfaces<'_>,
    producer: &tapa_ir::FifoEndpoint<'_>,
    fifo_name: &str,
) -> Result<u32, CodegenError> {
    rtl_fifo_width(modules, producer)
        .or_else(|| {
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

/// Only the data contains the payload and end-of-transmission bit.
pub(super) fn stream_wires<'a>(
    name: impl AsRef<str> + 'a,
    width: u32,
    pins: &'a [StreamPort],
) -> impl Iterator<Item = (String, u32)> + 'a {
    stream_signals(name, pins).map(move |(wire, pin)| (wire, pin.width(width)))
}

/// Prefer the reported group. Resolve collapsed arrays or occupied stems
/// by the data pin. Otherwise preserve the graph-width wires between
/// the child and an HLS group with an infix such as `_s`.
fn fifo_base(
    source: &ModulePorts<'_>,
    name: &str,
    fifo: &tapa_ir::InterconnectDefinition,
) -> String {
    if let Some(group) = source.module.fifos.get(name) {
        return group.primary.clone();
    }
    let base = tapa_ir::port::sanitize_array_name(name);
    let pins = stream_ports(fifo.consumed_by.is_none());
    let occupied = || stream_signals(&base, pins).any(|(wire, _)| source.pin(&wire).is_some());
    if source.singleton(name).is_none() && !occupied() {
        return base;
    }
    let data = pins[0].suffix;
    source
        .stream(name, data, false)
        .and_then(|pin| identifier(&pin.name).strip_suffix(data))
        .map_or(base, str::to_owned)
}

/// Only a complete group can serve as the child wires. A mixed or
/// partial group can leave a scalar on one of the natural spellings.
pub(super) fn direct_port(
    source: &ModulePorts<'_>,
    name: &str,
    fifo: &tapa_ir::InterconnectDefinition,
) -> bool {
    let base = fifo_base(source, name, fifo);
    let pins = stream_ports(fifo.consumed_by.is_none());
    pins.iter().all(|pin| {
        source
            .stream(name, pin.suffix, false)
            .and_then(|port| identifier(&port.name).strip_suffix(pin.suffix))
            == Some(base.as_str())
    })
}

/// Bind the element side of an external stream to its HLS spelling and,
/// for a Vitis or SLASH top, to its AXIS adapter.
fn connect_external<'a>(
    module: Option<(&mut Declarations<'_>, &ModulePorts<'a>)>,
    wires: &mut Vec<(String, u32)>,
    (ports, claimed): (&mut Vec<Port>, &mut HashSet<Cow<'a, str>>),
    (name, private): (&str, Option<&super::PrivateStream>),
    fifo: &FifoBindings<'_>,
    local: bool,
    axis: bool,
) -> Result<Option<ModuleInstance>, CodegenError> {
    let port = fifo
        .port
        .ok_or_else(|| CodegenError::FifoWidthUnresolved(name.to_owned()))?;
    let Some((mm, source)) = module else {
        return Ok(None);
    };
    // Each HLS pin can have its own infix. An AXIS adapter always
    // claims the complete group, identified by its data pin.
    let mut claim = |pin| match claimed.replace(pin) {
        Some(used) => Err(tapa_rtl::BuilderError::DuplicatePort(used.into_owned())),
        None => Ok(()),
    };
    let physical = fifo_base(source, name, fifo.definition);
    // Only prefer the lane alias when that AXIS group exists. A single
    // literal pin shared by two streams still fails the ownership check.
    let alias = (axis && port.chan_count.is_some())
        .then(|| source.controls.axis_alias(&physical))
        .flatten()
        .filter(|name| source.pin(&format!("{name}_TDATA")).is_some());
    let physical = alias.unwrap_or(physical);
    let base = private
        .filter(|p| !p.direct_port)
        .map_or(physical.as_str(), |p| p.stream.as_str());
    let width = crate::stream_wire_width(name, port.width)?;
    let input = fifo.consumer.is_some();
    // A forwarded port still checks the original HLS pins, but its child
    // binds them directly and needs no extra wires or assignments.
    for (wire, pin) in stream_signals(base, stream_ports(!input)) {
        let bits = pin.width(width);
        if let Some(port) = source.stream(name, pin.suffix, false) {
            let external = &port.name;
            claim(Cow::Borrowed(identifier(external)))?;
            ports.push(Port::new(external, pin.direction.into(), Width::bits(bits)));
            if local && identifier(external) != wire {
                let (dst, src) = match pin.direction {
                    PortDir::Input => (&wire, external),
                    PortDir::Output => (external, &wire),
                };
                mm.drive(dst, Expr::ident(src));
            }
        }
        if local || mm.has_port(&wire) {
            wires.push((wire, bits));
        }
    }
    let beat = port.plio_axis_width();
    let adapter = axis
        .then(|| {
            claim(Cow::Owned(format!("{physical}_TDATA")))?;
            axis_adapter(mm, (&physical, base), port.width, input, beat)
        })
        .transpose()?;
    if fifo.frame.is_some() {
        let frame = rtl_array_name(private.map_or(name, |p| p.stream.as_str()));
        if input {
            join_streams(mm, base, &frame);
        } else {
            join_streams(mm, &frame, base);
        }
    }
    Ok(adapter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{connect_stream, hls, leaf, mmap_leaf, port, task};
    use crate::rtl_fixture::{empty_module, parse_module, RtlAssertions};
    use serde_json::json;
    use tapa_rtl::mutation::MutableModule;
    use tapa_rtl::BuilderError;

    #[test]
    fn fifo_instance_has_params() {
        let inst = build_fifo_instance(("data_q", None), 32, 16, false, None);
        assert_eq!(inst.module_name, "fifo");
        assert_eq!(inst.instance_name, "data_q_fifo");
        assert_eq!(inst.params.len(), 3);
        // clk + reset + 4 read + 4 write = 10
        assert_eq!(inst.ports.len(), 10);
        let text = inst.to_string();
        text.assert_contains(&[".ADDR_WIDTH(4)", ".if_read_ce(1'b1)", ".if_write_ce(1'b1)"]);
    }

    #[test]
    fn fifo_instance_addr_width_matches_depth() {
        let inst = build_fifo_instance(("deep_q", None), 65, 4096, false, None);
        let text = inst.to_string();
        text.assert_contains(&[".ADDR_WIDTH(12)", ".DEPTH(4096)"]);
    }

    #[test]
    fn zero_body_crossing_uses_head_and_tail_pipeline() {
        let inst = build_fifo_instance(("data_q", None), 32, 16, true, Some(0));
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
        let inst = build_fifo_instance(("data_q", None), 32, 16, true, Some(2));
        assert_eq!(inst.module_name, "tapa_hs_pipeline");
        assert!(inst
            .params
            .iter()
            .any(|param| param.param_name == "BODY_LEVEL" && param.value == Expr::int(2)));
    }

    #[test]
    fn floorplanned_shallow_colocated_fifo_registers_ready_without_data_pipeline() {
        let inst = build_fifo_instance(("data_q", None), 33, 16, true, None);
        let text = inst.to_string();
        assert_eq!(inst.module_name, "fifo_almost_full");
        text.assert_contains(&[".ADDR_WIDTH(5)", ".DEPTH(21)", ".GRACE_PERIOD(1)"])
            .assert_excludes(&["BODY_LEVEL"]);
    }

    #[test]
    fn registered_ready_fifo_is_limited_to_floorplanned_shallow_colocated_streams() {
        let build = |depth, floorplanned, crossing_level| {
            build_fifo_instance(("data_q", None), 33, depth, floorplanned, crossing_level)
        };

        assert_eq!(build(64, true, None).module_name, "fifo_almost_full");
        assert_eq!(build(65, true, None).module_name, "fifo");
        assert_eq!(build(16, false, None).module_name, "fifo");
        assert_eq!(build(16, true, Some(0)).module_name, "tapa_hs_pipeline");
    }

    #[test]
    fn fifo_instance_sanitizes_indexed_names() {
        let inst = build_fifo_instance(("qs[24]_Network", None), 32, 16, false, None);
        let text = inst.to_string();
        text.assert_contains(&["qs_24_Network_fifo", ".if_dout(qs_24_Network_dout)"])
            .assert_excludes(&["qs[24]"]);
    }

    fn adapter(name: &str, width: u32, input: bool) -> String {
        let mut mm = empty_module("m");
        axis_adapter(&mut mm.declarations(), (name, name), width, input, None)
            .unwrap()
            .to_string()
    }

    #[test]
    fn axis_requires_the_byte_aligned_payload_in_the_declared_direction() {
        let header = r"module m #(parameter W=40)(input [W-1:0] \data_TDATA ); endmodule";
        let mut mm = MutableModule::from_parsed(parse_module(header));
        let mut pins = mm.declarations();
        axis_adapter(&mut pins, ("data", "data"), 33, true, None).unwrap();
        for (width, input) in [(41, true), (33, false)] {
            assert!(matches!(
                axis_adapter(&mut pins, ("data", "data"), width, input, None),
                Err(CodegenError::RtlBuilder(
                    BuilderError::ConflictingDeclaration { .. }
                ))
            ));
        }
    }

    #[test]
    fn axis_input_adapter() {
        let text = adapter("data_in", 32, true);
        text.assert_contains(&[
            "axis_to_stream_adapter #(",
            ".DATA_WIDTH(32)",
            ".s_axis_tdata(data_in_TDATA)",
            ".m_stream_dout(data_in_dout)",
        ]);
    }

    #[test]
    fn axis_output_adapter() {
        let text = adapter("data_out", 64, false);
        text.assert_contains(&[
            "stream_to_axis_adapter #(",
            ".DATA_WIDTH(64)",
            ".s_stream_din(data_out_din)",
            ".m_axis_tlast(data_out_TLAST)",
        ]);
    }

    #[test]
    fn fifo_width_topology_fallback_uses_bound_wire_width() {
        let top = task("top", "upper", |t| {
            for (fifo, output, input) in [
                ("narrow_fifo", "narrow", "narrow_in"),
                ("wide_fifo", "wide[0]", "wide_in[0]"),
            ] {
                connect_stream(t, fifo, 2, ("producer", output), ("consumer", input));
            }
        });
        // Test the bound literal port wide[0] alongside an array named wide.
        let consumer = leaf(
            "consumer",
            [
                port("istream", "narrow_in", "uint8_t", 8),
                port("istreams", "wide_in", "uint32_t", 32),
            ],
        );
        let producer = leaf(
            "producer",
            [
                port("ostream", "narrow", "uint8_t", 8),
                port("ostreams", "wide", "uint64_t", 64),
                port("ostream", "wide[0]", "uint32_t", 32),
            ],
        );
        let program = hls([top, consumer, producer]);
        let mut state = TopologyWithRtl::new(program);

        let design = &state.design;
        let top = &design.tasks["top"];
        let fifos = tapa_ir::task::PortDeclarations::of_tasks(&design.tasks)
            .fifo_bindings(design, "top", top);
        let narrow = fifos["narrow_fifo"].producer.unwrap();
        let wide = fifos["wide_fifo"].producer.unwrap();
        assert_eq!(
            resolve_fifo_width(&state.interfaces(), &narrow, "narrow_fifo").unwrap(),
            9
        );
        assert_eq!(
            resolve_fifo_width(&state.interfaces(), &wide, "wide_fifo").unwrap(),
            33
        );

        state.module_map.insert(
            "producer".into(),
            parse_module(
                "module producer #(parameter WIDTH = 17) \
                 (output wire [WIDTH - 1:0] narrow_s_din, output wire [2 * WIDTH - 1:0] wide_0_s_din); endmodule",
            ).into(),
        );
        assert_eq!(
            resolve_fifo_width(&state.interfaces(), &narrow, "narrow_fifo").unwrap(),
            17,
            "a known child pin width takes precedence over the logical element"
        );
        assert_eq!(
            resolve_fifo_width(&state.interfaces(), &wide, "wide_fifo").unwrap(),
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
        let top = task("top", "upper", |t| {
            t["tasks"]["producer"] =
                json!([{"args": {"mem": {"arg": "orphan_fifo", "cat": "mmap"}}}]);
            t["fifos"]["orphan_fifo"] = json!({
                "depth": 2, "produced_by": ["producer", 0], "consumed_by": ["consumer", 0]
            });
        });
        let program = hls([top, mmap_leaf("producer", "mem")]);
        let state = TopologyWithRtl::new(program);
        let top = &state.design.tasks["top"];
        let producer = state
            .interfaces()
            .declarations
            .fifo_bindings(&state.design, "top", top)["orphan_fifo"]
            .producer
            .unwrap();
        let err = resolve_fifo_width(&state.interfaces(), &producer, "orphan_fifo")
            .expect_err("mmap-only producer has no stream width");
        assert!(
            matches!(err, CodegenError::FifoWidthUnresolved(ref f) if f == "orphan_fifo"),
            "expected FifoWidthUnresolved(orphan_fifo), got {err:?}"
        );
    }
}
