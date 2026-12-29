//! Rings: a frame argument of a Vitis top, carried by a ring of frame slots
//! in device memory in place of an AXIS port (see [`tapa_ir::Ring`]). The
//! `frame_ring` mover sits between the argument's channel and an
//! `async_mmap` bridge onto the argument's own M-AXI port; its registers
//! belong to the control slave (see `s_axi`). The channel is the frame
//! channel of a view, or an ordinary FIFO before a leaf's
//! `[[tapa::frame(N)]]` stream port (see [`RingChannel::Stream`]). An output
//! ring holds the top's done until everything released into its channel is
//! in memory: its `drained` net gates the top's done beside the children's
//! `is_done` nets, but not a distributed controller's clear, since a drained
//! ring is also the idle state.
//!
//! The PL kernel of an AI Engine top (see [`tapa_ir::TopFrames::Rings`])
//! has no channel: each ring moves its frames to or from the argument's
//! PLIO ([`tapa_ir::ring_plio`]), and an output ring's `drained` net is a
//! `ring_count`'s, which ends a run once the frame count the AI Engine
//! sends on [`tapa_ir::ring_count_plio`] is in memory.

use std::collections::BTreeMap;

use tapa_ir::port::rtl_array_name;
use tapa_ir::Ring;
use tapa_protocol::{
    PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_IDLE, HANDSHAKE_RST, HANDSHAKE_START,
};
use tapa_rtl::builder::{Expr, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;

use super::async_mmap::Bridge;
use super::fifos::stream_side;
use super::frames::frame_wire;
use crate::error::CodegenError;
use crate::state::{Interfaces, ModulePorts};

/// Bits of a ring request's element count (`frame_ring`'s `LEN_WIDTH`).
const LEN_WIDTH: u32 = 32;

/// Elements the ordinary FIFO of a ring holds: the mover moves elements as
/// they come, so it needs no whole frame.
pub(super) const RING_FIFO_DEPTH: u32 = 2;

/// Output rings gate both local and distributed completion.
pub(super) struct RingPins {
    pub(super) ring: Ring,
    pub(super) drained: Option<String>,
}

pub(super) fn drained_signals(rings: &[RingPins]) -> impl Iterator<Item = &str> {
    rings.iter().filter_map(|pins| pins.drained.as_deref())
}

/// Element width and storage of a ring's local channel. A PLIO has none.
pub(super) enum RingChannel {
    Frame(u32),
    Stream(u32),
}

/// Instantiate the ring movers in the top's argument order.
pub(super) fn instantiate_rings(
    interfaces: &Interfaces<'_>,
    mut module: Option<(&mut Declarations<'_>, &ModulePorts<'_>)>,
    channels: &BTreeMap<&str, RingChannel>,
    wires: &super::WireNames,
) -> Result<(), CodegenError> {
    let graph = interfaces.graph;
    for RingPins { ring, drained } in &wires.rings {
        // The argument's frame channel, or for an AI Engine top's PL kernel
        // the argument's PLIO.
        let channel = channels.get(ring.port.as_str());
        let width = match channel {
            Some(RingChannel::Frame(width) | RingChannel::Stream(width)) => *width,
            None if graph.tasks[&graph.top].fifos.contains_key(&ring.port) => {
                return Err(CodegenError::FifoWidthUnresolved(ring.port.clone()));
            }
            None => interfaces
                .declarations
                .port(&graph.top, &ring.port)
                .map_or(0, |p| p.width),
        };
        ring.byte_len(width)
            .map_err(|problem| CodegenError::FrameChannel {
                fifo: ring.port.clone(),
                problem,
            })?;
        let Some((mm, source)) = module.as_mut() else {
            continue;
        };
        let controls = &source.controls;
        let plio = channel.is_none().then(|| tapa_ir::ring_plio(&ring.port));
        let name = rtl_array_name(&ring.port);
        let memory = controls.memory(&ring.port);
        super::m_axi::declare_master(mm, source, &memory, width, AXI_ID_WIDTH)?;
        let mut mover = super::clocked("frame_ring", format!("{name}_ring"), "rst");
        let bridge = format!("{}bus_ring_{name}", wires.prefix);
        let interface = Bridge::ring(ring.input, width, AXI_ADDR_WIDTH + LEN_WIDTH);
        interface.instantiate(
            mm,
            &bridge,
            &super::m_axi::wire_prefix(&memory),
            None,
            format!("{}_mmap", mover.instance_name),
            Expr::ident(HANDSHAKE_RST),
        )?;
        if let Some(drained) = drained {
            mm.require_wire(drained, 1)?;
        }
        let plain = matches!(channel, Some(RingChannel::Stream(_)));
        let stream = if let Some(plio) = &plio {
            super::fifos::add_plio_adapter(mm, source, plio, wires)?
        } else {
            wires
                .streams
                .get(ring.port.as_str())
                .map_or(&*name, |p| p.stream.as_str())
        };
        let ports = &mut mover.ports;
        let base = wires.offset(Some(source), &memory);
        mm.require_wire(&base, AXI_ADDR_WIDTH)?;
        ports.push(PortArg::signal("base", base));
        let registers = controls.ring_registers(&ring.port).map(|mut register| {
            register.name = wires.input(None, register.name);
            register
        });
        for (register, port) in registers
            .iter()
            .zip(["host_frames", "kernel_frames", "shape"])
        {
            mm.require_wire(&register.name, register.bits)?;
            ports.push(PortArg::signal(port, &register.name));
        }
        for (prefix, writes) in [("out", true), ("in", false)] {
            let active = (ring.input == writes).then_some(stream);
            ports.extend(stream_side(prefix, writes, active, width + 1));
        }
        // Only a local output ring counts its producer's releases. A PLIO
        // receives a separate frame count through `add_ring_count`.
        let (released, done) = if let (Some(drained), None) = (drained, &plio) {
            let released = if plain {
                Expr::lit(format!("{stream}_write & {stream}_full_n"))
            } else {
                Expr::ident(frame_wire(stream, true, "_release_write").concat())
            };
            (released, Expr::ident(drained))
        } else {
            (Expr::lit("1'b0"), Expr::lit(""))
        };
        ports.push(PortArg::new("released", released));
        ports.push(PortArg::new("drained", done));
        ports.extend(interface.fifo_portargs(&bridge, PortDir::Input));
        mm.add_instance(mover.with_params(ring_params(ring, width, plain)));
        if let (Some(drained), Some(_)) = (drained, &plio) {
            add_ring_count(mm, source, ring, &registers[1].name, drained, wires)?;
        }
    }
    Ok(())
}

/// The parameters of `ring`'s `frame_ring` mover; `plain` when its channel
/// is an ordinary FIFO (see [`RingChannel::Stream`]).
fn ring_params(ring: &Ring, width: u32, plain: bool) -> Vec<ParamArg> {
    let mut params = vec![
        ParamArg::int("DATA_WIDTH", width),
        ParamArg::int("FRAME", ring.frame),
        ParamArg::int("SLOTS", ring.slots),
        ParamArg::int("INPUT", ring.input),
        ParamArg::int("ADDR_WIDTH", AXI_ADDR_WIDTH),
        ParamArg::int("LEN_WIDTH", LEN_WIDTH),
    ];
    if plain && !ring.input {
        params.push(ParamArg::int("RELEASED_ELEMENTS", 1u32));
    }
    params
}

/// The count PLIO of an AI Engine top's output ring, and the `ring_count`
/// driving the ring's `drained` net from it.
fn add_ring_count(
    mm: &mut Declarations<'_>,
    source: &ModulePorts<'_>,
    ring: &Ring,
    kernel_frames: &str,
    drained: &str,
    wires: &super::WireNames,
) -> Result<(), CodegenError> {
    let count = tapa_ir::ring_count_plio(&ring.port);
    let count = super::fifos::add_plio_adapter(mm, source, &count, wires)?;
    let name = rtl_array_name(&ring.port);
    let mut counter = super::clocked("ring_count", format!("{name}_ring_count"), "rst");
    counter.ports.extend([
        PortArg::new(
            "start",
            Expr::lit(format!("{HANDSHAKE_START} & {HANDSHAKE_IDLE}")),
        ),
        PortArg::signal("kernel_frames", kernel_frames),
    ]);
    counter
        .ports
        .extend(stream_side("count", false, Some(count), u32::BITS + 1));
    counter.ports.push(PortArg::signal("ended", drained));
    mm.add_instance(counter);
    Ok(())
}
