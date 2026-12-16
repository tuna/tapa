//! Frame channels: the storage of a stream with a frame port at either end.
//!
//! A frame port (`tapa::iframes` / `tapa::oframes`) reaches its leaf's RTL
//! as a one-port memory interface plus acquire and release token FIFOs
//! (`tapa_protocol::frame_signals`). Its stream becomes a `frame_channel`
//! instance of `max(2, depth / frame)` banks instead of a FIFO, in the task
//! that declares the stream; an end that is an ordinary stream port connects
//! to the channel's element-stream side. An upper task between the channel
//! and the frame port carries the view's signals through its own port in
//! place of the stream's. A stream the top takes as an argument gets a
//! channel of two banks in the top, whose element side is that argument.
//! A channel whose ends the floorplan puts in different slots is copied
//! (see [`instantiate_frame_channel`]).

use std::collections::{HashMap, HashSet};

use tapa_ir::port::ArgCategory;
use tapa_ir::{frame_channel_half_instance_names, FifoBindings};
use tapa_protocol::{
    frame_signal_width, frame_signals, stream_ports, FrameSignal, PortDir, StreamPort,
    FRAME_BANK_BITS, HANDSHAKE_CLK, HANDSHAKE_RST, ISTREAM_PORTS, OSTREAM_PORTS,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::{identifier, sanitize_array_name};
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::BuilderError;

use crate::error::CodegenError;
use crate::state::{Interfaces, ModulePorts};

/// Producer and consumer, in frame channel interface order.
const SIDES: [ArgCategory; 2] = [ArgCategory::Oframes, ArgCategory::Iframes];

/// One frame channel: its shape, and the widths of its memory.
pub(super) struct FrameChannel {
    shape: tapa_ir::FrameChannel,
    pub(super) data_width: u32,
    addr_width: u32,
    /// Element side of the channel, including the end-of-transmission bit.
    pub(super) copy_width: u32,
}

/// The frame data and address buses used by the channel.
pub(super) fn frame_widths<'a, 'm: 'a>(
    fifo: &FifoBindings<'_>,
    shape: tapa_ir::FrameChannel,
    module: impl Fn(&str) -> Option<&'a ModulePorts<'m>>,
) -> (u32, u32) {
    let views = [
        fifo.producer.filter(|_| shape.producer_view),
        fifo.consumer.filter(|_| shape.consumer_view),
    ]
    .map(|end| end?.binding);
    let width = views
        .iter()
        .flatten()
        .next()
        .and_then(|binding| binding.port)
        .map_or(0, |port| port.width);
    let pins = views.map(|binding| {
        let binding = binding?;
        let module = module(binding.invocation.0)?;
        Some((module, sanitize_array_name(binding.port_name)))
    });
    let rtl = |suffix: &str| {
        pins.iter()
            .flatten()
            .filter_map(|(module, base)| module.pin_width(&format!("{base}{suffix}")))
            .max()
    };
    let data_width = rtl("_buf_d0").or_else(|| rtl("_buf_q0")).unwrap_or(width);
    let addr_width = rtl("_buf_address0")
        .unwrap_or_else(|| frame_signal_width(FrameSignal::Address, width, shape.frame));
    (data_width, addr_width)
}

/// Resolve the frame channel's RTL widths. The banks must fit the
/// `FRAME_BANK_BITS` token.
pub(super) fn frame_channel(
    modules: &Interfaces<'_>,
    fifo_name: &str,
    fifo: &FifoBindings<'_>,
) -> Result<Option<FrameChannel>, CodegenError> {
    let Some(shape) = fifo.frame else {
        return Ok(None);
    };
    let (data_width, addr_width) = frame_widths(fifo, shape, |name| modules.get(name));
    if shape.banks > 1 << FRAME_BANK_BITS {
        return Err(CodegenError::FrameChannel {
            fifo: fifo_name.to_owned(),
            problem: format!(
                "its depth {} holds {} frames of {}, and a frame channel holds \
                 at most {}",
                fifo.definition.depth.unwrap_or(0),
                shape.banks,
                shape.frame,
                1u32 << FRAME_BANK_BITS
            ),
        });
    }
    Ok(Some(FrameChannel {
        shape,
        data_width,
        addr_width,
        copy_width: crate::stream_wire_width(fifo_name, data_width)?,
    }))
}

/// The wire joining one frame-port signal of the channel `fifo`'s producer
/// (`w`) or consumer (`r`) to the channel.
pub(super) fn frame_wire(fifo: &str, cat: ArgCategory, suffix: &str) -> String {
    let side = if cat.is_output_stream() { "w" } else { "r" };
    format!("{}_{side}{suffix}", sanitize_array_name(fifo))
}

/// The two views describe the producer and consumer sides of this
/// instance, whether it holds the whole channel or a single half.
fn frame_instance(
    name: &str,
    channel: &FrameChannel,
    instance: &str,
    views: [bool; 2],
    elements: &str,
) -> ModuleInstance {
    let mut ports = vec![
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("reset", HANDSHAKE_RST),
    ];
    for (view, cat) in views.into_iter().zip(SIDES) {
        let side = if cat.is_output_stream() { "w" } else { "r" };
        for &(suffix, dir, _) in frame_signals(cat.is_output_stream()) {
            if suffix == "_release_din" {
                continue;
            }
            let port = format!("{side}{suffix}");
            let connection = if view {
                Expr::ident(frame_wire(name, cat, suffix))
            } else if dir == PortDir::Output {
                Expr::lit("'d0") // an input of the channel nothing drives
            } else {
                continue;
            };
            ports.push(PortArg::new(port, connection));
        }
        for pin in stream_ports(cat.is_output_stream()) {
            let suffix = pin.suffix;
            let port = format!("if{suffix}");
            if !view {
                ports.push(PortArg::signal(port, format!("{elements}{suffix}")));
            } else if pin.direction == PortDir::Output {
                ports.push(PortArg::new(port, Expr::lit("'d0")));
            }
        }
    }
    ModuleInstance::new("frame_channel", instance)
        .with_params(vec![
            ParamArg::int("DATA_WIDTH", channel.data_width),
            ParamArg::int("FRAME", channel.shape.frame),
            ParamArg::int("BANKS", channel.shape.banks),
            ParamArg::int("ADDR_WIDTH", channel.addr_width),
            ParamArg::int("BANK_WIDTH", FRAME_BANK_BITS),
            ParamArg::int("W_VIEW", views[0]),
            ParamArg::int("R_VIEW", views[1]),
        ])
        .with_ports(ports)
}

/// A local channel shares banks between both ends. Across slots each
/// view holds its own banks and copies released frames through the stream
/// pipeline. An element-stream end binds directly to that pipeline.
pub(super) fn instantiate_frame_channel(
    mm: &mut Declarations<'_>,
    wires: &mut Vec<(String, u32)>,
    name: &str,
    channel: &FrameChannel,
    split: bool,
) {
    let base = sanitize_array_name(name);
    let elements = |wires: &mut Vec<_>, base: &str, pins: &[StreamPort]| {
        wires.extend(super::fifos::stream_wires(base, channel.copy_width, pins));
    };
    let views = [channel.shape.producer_view, channel.shape.consumer_view];
    for (view, cat) in views.into_iter().zip(SIDES) {
        if !view {
            if !split {
                elements(wires, &base, stream_ports(cat.is_output_stream()));
            }
            continue;
        }
        for &(suffix, _, signal) in frame_signals(cat.is_output_stream()) {
            let width = if signal == FrameSignal::Address {
                channel.addr_width
            } else {
                frame_signal_width(signal, channel.data_width, channel.shape.frame)
            };
            wires.push((frame_wire(name, cat, suffix), width));
        }
    }
    let instance = |instance, views, wires| frame_instance(name, channel, instance, views, wires);
    if !split {
        mm.add_instance(instance(&format!("{base}_fifo"), views, &base));
        return;
    }
    elements(wires, &base, OSTREAM_PORTS);
    elements(wires, &base, ISTREAM_PORTS);
    let [send, recv] = frame_channel_half_instance_names(name);
    if views[0] {
        mm.add_instance(instance(&send, [true, false], &send));
        elements(wires, &send, ISTREAM_PORTS);
        join_streams(mm, &send, &base);
    }
    if views[1] {
        mm.add_instance(instance(&recv, [false, true], &recv));
        elements(wires, &recv, OSTREAM_PORTS);
        join_streams(mm, &base, &recv);
    }
}

/// Move elements from the stream read on the wires `from` (`_dout`,
/// `_empty_n`, `_read`) into the stream written on the wires `to` (`_din`,
/// `_full_n`, `_write`): one whenever one is there and the other has room.
pub(super) fn join_streams(mm: &mut Declarations<'_>, from: &str, to: &str) {
    let signal = |base: &str, suffix: &str| Expr::ident(format!("{base}{suffix}"));
    let moves = || Expr::logical_and(signal(from, "_empty_n"), signal(to, "_full_n"));
    mm.drive(format!("{to}_din"), signal(from, "_dout"));
    mm.drive(format!("{to}_write"), moves());
    mm.drive(format!("{from}_read"), moves());
}

/// Replace the stream ports of the upper task that carry a view
/// (see [`tapa_ir::TaskGraph::view_frame`]) with that view's frame-port signals,
/// which its tasks bind straight through.
pub(super) fn thread_views(
    interfaces: &Interfaces<'_>,
    mm: &mut MutableModule,
    owner: &str,
    source: &ModulePorts<'_>,
    view_frame: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(), BuilderError> {
    let task = &interfaces.graph.tasks[owner];
    // Bindings name each channel of an array separately. Only a channel
    // forwarded to a view changes interface, even in a mixed array.
    let mut views = HashMap::<&str, Vec<_>>::new();
    let mut stale = HashSet::new();
    for ((child, ..), child_port, arg) in task.arguments() {
        let Some(name) = arg.name() else { continue };
        if !arg.cat.is_stream()
            || task
                .fifos
                .get(name)
                .is_some_and(|f| interfaces.owns_fifo(owner, f))
        {
            continue;
        }
        let Some(port) = interfaces.declarations.port(owner, name) else {
            continue;
        };
        let Some(frame) = view_frame(child, child_port) else {
            continue;
        };
        views.entry(&port.name).or_default().push((name, frame));
        let data = stream_ports(port.cat.is_output_stream())
            .iter()
            .filter_map(|pin| source.stream(name, pin.suffix, false));
        let peek = ISTREAM_PORTS
            .iter()
            .map(|pin| pin.suffix)
            .chain([""])
            .filter_map(|suffix| source.stream(name, suffix, true));
        stale.extend(data.chain(peek).map(|pin| identifier(&pin.name)));
    }
    if views.is_empty() {
        return Ok(());
    }
    // A replacement may need the name of a different, obsolete FIFO pin.
    mm.inner
        .ports
        .retain(|p| !stale.contains(identifier(&p.name)));
    let mut pins = mm.declarations();
    // Keep the upper task's declaration order independent of its invocations.
    for port in &task.ports {
        for (name, frame) in views.remove(port.name.as_str()).unwrap_or_default() {
            crate::template::frame_ports(name, port, frame)
                .try_for_each(|p| pins.require_port(p))?;
        }
    }
    Ok(())
}
