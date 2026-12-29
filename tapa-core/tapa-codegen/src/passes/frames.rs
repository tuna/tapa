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

use std::collections::HashMap;

use tapa_ir::port::rtl_array_name;
use tapa_ir::{frame_channel_half_instance_names, FifoBindings};
use tapa_protocol::{
    frame_address_width, frame_signals, stream_ports, PortDir, StreamPort, FRAME_BANK_BITS,
    ISTREAM_PORTS, OSTREAM_PORTS,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::identifier;
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::BuilderError;

use crate::error::CodegenError;
use crate::state::{Interfaces, ModulePorts};

/// One frame channel: its shape, and the widths of its memory.
pub(super) struct FrameChannel {
    shape: tapa_ir::FrameChannel,
    pub(super) data_width: u32,
    addr_width: u32,
    /// Element side of the channel, including the end-of-transmission bit.
    pub(super) copy_width: u32,
}

/// Only the writer owns the frame data input and only the reader
/// owns the data output. The other spelling can belong to a scalar.
pub(super) fn frame_views<'g>(
    fifo: &FifoBindings<'g>,
    shape: tapa_ir::FrameChannel,
) -> [Option<tapa_ir::PortBinding<'g>>; 2] {
    [
        fifo.producer.filter(|_| shape.producer_view),
        fifo.consumer.filter(|_| shape.consumer_view),
    ]
}

pub(super) fn frame_pin(module: &ModulePorts<'_>, formal: &str, suffix: &str) -> Option<u32> {
    module.pin_width(&[rtl_array_name(formal).as_ref(), suffix].concat())
}

/// The copy stream and both memory ports share a single payload width.
pub(super) fn frame_channel(
    modules: &Interfaces<'_>,
    views: &tapa_ir::graph::ForwardedPorts<'_, '_>,
    wires: &super::WireNames<'_>,
    fifo_name: &str,
    fifo: &FifoBindings<'_>,
) -> Result<Option<FrameChannel>, CodegenError> {
    let Some(shape) = fifo.frame else {
        return Ok(None);
    };
    let copy_width = wires.streams[fifo_name].width;
    let invalid = |problem| CodegenError::FrameChannel {
        fifo: fifo_name.to_owned(),
        problem,
    };
    if shape.banks > 1 << FRAME_BANK_BITS {
        return Err(invalid(format!(
            "its depth {} holds {} frames of {}, and a frame channel holds \
                 at most {}",
            fifo.definition.depth.unwrap_or(0),
            shape.banks,
            shape.frame,
            1u32 << FRAME_BANK_BITS
        )));
    }
    let minimum = (u64::from(shape.banks) * u64::from(shape.frame) - 1).bit_width();
    let mut address = None;
    for end in frame_views(fifo, shape).into_iter().flatten() {
        let Some((task, port)) = views.frame_view(end.invocation.0, end.port_name) else {
            continue;
        };
        let Some(module) = modules.get(task) else {
            continue;
        };
        if let Some(bits) = frame_pin(module, &port.name, "_buf_address0") {
            if bits < minimum {
                return Err(invalid(format!(
                    "`{}.{}_buf_address0` needs at least {minimum} address bits, found {bits}",
                    task,
                    rtl_array_name(&port.name)
                )));
            }
            if task == end.invocation.0 {
                address = address.max(Some(bits));
            }
        }
    }
    Ok(Some(FrameChannel {
        shape,
        data_width: copy_width - 1,
        addr_width: address.unwrap_or_else(|| frame_address_width(shape.frame)),
        copy_width,
    }))
}

fn side(writes: bool) -> &'static str {
    if writes {
        "w"
    } else {
        "r"
    }
}

/// Borrow the same frame pin fragments for collision checks and emission.
pub(super) fn frame_wire<'a>(base: &'a str, writes: bool, suffix: &'a str) -> [&'a str; 4] {
    [base, "_", side(writes), suffix]
}

/// The two views describe the producer and consumer sides of this
/// instance, whether it holds the whole channel or a single half.
fn frame_instance(
    base: &str,
    channel: &FrameChannel,
    instance: &str,
    views: [bool; 2],
    elements: &str,
) -> ModuleInstance {
    let mut storage = super::clocked("frame_channel", instance, "reset");
    // The leaf drives a channel input. Tie it low on the inactive
    // interface and leave the channel outputs open.
    let mut connect = |pin: &str, wire: Option<String>, suffix: &str, dir, width| {
        let value = match wire {
            Some(name) => Expr::ident(name),
            None if dir == PortDir::Output => Expr::int_const(width, 0),
            None => return,
        };
        storage
            .ports
            .push(PortArg::new([pin, suffix].concat(), value));
    };
    for (view, writes) in views.into_iter().zip([true, false]) {
        for &(suffix, dir, signal) in frame_signals(writes) {
            if suffix != "_release_din" {
                let wire = view.then(|| frame_wire(base, writes, suffix).concat());
                let width = signal.width(channel.data_width, channel.addr_width);
                connect(side(writes), wire, suffix, dir, width);
            }
        }
        for pin in stream_ports(writes) {
            let wire = (!view).then(|| [elements, pin.suffix].concat());
            let width = pin.width(channel.copy_width);
            connect("if", wire, pin.suffix, pin.direction, width);
        }
    }
    storage.with_params(vec![
        ParamArg::int("DATA_WIDTH", channel.data_width),
        ParamArg::int("FRAME", channel.shape.frame),
        ParamArg::int("BANKS", channel.shape.banks),
        ParamArg::int("ADDR_WIDTH", channel.addr_width),
        ParamArg::int("BANK_WIDTH", FRAME_BANK_BITS),
        ParamArg::int("W_VIEW", views[0]),
        ParamArg::int("R_VIEW", views[1]),
    ])
}

/// A local channel shares banks between both ends. Across slots each
/// view holds its own banks and copies released frames through the stream
/// pipeline. An element-stream end binds directly to that pipeline.
pub(super) fn instantiate_frame_channel(
    mm: &mut Declarations<'_>,
    wires: &mut Vec<(String, u32)>,
    (name, private): (&str, Option<&str>),
    channel: &FrameChannel,
    split: bool,
) {
    let base = rtl_array_name(private.unwrap_or(name));
    let elements = |wires: &mut Vec<_>, base: &str, pins: &[StreamPort]| {
        wires.extend(super::fifos::stream_wires(base, channel.copy_width, pins));
    };
    let views = [channel.shape.producer_view, channel.shape.consumer_view];
    for (view, writes) in views.into_iter().zip([true, false]) {
        if !view {
            if !split {
                elements(wires, &base, stream_ports(writes));
            }
            continue;
        }
        for &(suffix, _, signal) in frame_signals(writes) {
            let width = signal.width(channel.data_width, channel.addr_width);
            wires.push((frame_wire(&base, writes, suffix).concat(), width));
        }
    }
    let instance = |instance, views, wires| frame_instance(&base, channel, instance, views, wires);
    if !split {
        let storage = format!("{}_fifo", rtl_array_name(name));
        mm.add_instance(instance(&storage, views, &base));
        return;
    }
    elements(wires, &base, OSTREAM_PORTS);
    elements(wires, &base, ISTREAM_PORTS);
    let owners = frame_channel_half_instance_names(name);
    let renamed = private.map(frame_channel_half_instance_names);
    let [send, recv] = renamed.as_ref().unwrap_or(&owners);
    if views[0] {
        mm.add_instance(instance(&owners[0], [true, false], send));
        elements(wires, send, ISTREAM_PORTS);
        join_streams(mm, send, &base);
    }
    if views[1] {
        mm.add_instance(instance(&owners[1], [false, true], recv));
        elements(wires, recv, OSTREAM_PORTS);
        join_streams(mm, &base, recv);
    }
}

/// FIFO signals in protocol order, for either end of a transfer.
pub(super) fn side_pins(base: &str, writes: bool) -> [String; 3] {
    stream_ports(writes).map(|pin| [base, pin.suffix].concat())
}

pub(super) fn join_streams(mm: &mut Declarations<'_>, from: &str, to: &str) {
    join_pins(mm, side_pins(from, false), side_pins(to, true));
}

/// Forward one word whenever the sender has data and the receiver has room.
pub(super) fn join_pins(
    mm: &mut Declarations<'_>,
    [out, valid, read]: [String; 3],
    [input, ready, write]: [String; 3],
) {
    let moves = Expr::logical_and(Expr::ident(valid), Expr::ident(ready));
    mm.drive(input, Expr::ident(out));
    mm.drive(write, moves.clone());
    mm.drive(read, moves);
}

/// Replace forwarded streams with their frame pins (see
/// [`tapa_ir::TaskGraph::view_frame`]). Keep the same declaration batch
/// for the remaining parent wiring so each pin is indexed once.
pub(super) fn thread_views<'a>(
    mm: &'a mut MutableModule,
    task: &tapa_ir::Task,
    source: &ModulePorts<'_>,
    streams: &super::StreamBindings<'_>,
) -> Result<Declarations<'a>, BuilderError> {
    let mut views = HashMap::<&str, Vec<_>>::new();
    let mut owners = HashMap::<&str, Option<&str>>::new();
    for (_, _, arg) in task.arguments().filter(|(_, _, arg)| arg.cat.is_stream()) {
        let Some(name) = arg.name() else { continue };
        let fifo = &streams[name];
        if fifo.definition.depth.is_some() {
            continue;
        }
        if let Some((port, channel)) = fifo.port.zip(fifo.frame) {
            views
                .entry(&port.name)
                .or_default()
                .push((name, channel.frame));
        }
        let output = arg.cat.is_output_stream();
        let data = stream_ports(output)
            .iter()
            .filter_map(|pin| source.stream(name, pin.suffix, false));
        let peek = ISTREAM_PORTS
            .iter()
            .filter(|p| !output && (fifo.frame.is_some() || p.direction == PortDir::Input))
            .map(|pin| pin.suffix)
            .chain(output.then_some(""))
            .filter_map(|suffix| source.stream(name, suffix, true));
        // A replaced peek can be another lane's active primary. Keep a
        // shared pin for its remaining owner, including its own peek.
        for pin in data.chain(peek) {
            let pin = identifier(&pin.name);
            let owner = owners.entry(pin).or_default();
            if fifo.frame.is_none() && owner.replace(name).is_some_and(|other| other != name) {
                return Err(BuilderError::DuplicatePort(pin.to_owned()));
            }
        }
    }
    if views.is_empty() {
        return Ok(mm.declarations());
    }
    mm.inner
        .ports
        .retain(|p| owners.get(identifier(&p.name)) != Some(&None));
    let mut pins = mm.declarations();
    // Keep the upper task's declaration order independent of its invocations.
    for port in &task.ports {
        for (name, frame) in views.remove(port.name.as_str()).unwrap_or_default() {
            crate::template::frame_ports(name, port, frame)
                .try_for_each(|p| pins.require_port(p))?;
        }
    }
    Ok(pins)
}
