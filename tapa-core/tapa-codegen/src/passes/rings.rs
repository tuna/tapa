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

use tapa_ir::port::ArgCategory;
use tapa_ir::{Ring, RingRegister};
use tapa_protocol::{
    stream_ports, PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK, HANDSHAKE_IDLE,
    HANDSHAKE_RST, HANDSHAKE_START, M_AXI_PREFIX,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;

use super::async_mmap::Bridge;
use super::frames::frame_wire;
use crate::error::CodegenError;

/// Bits of a ring request's element count (`frame_ring`'s `LEN_WIDTH`).
const LEN_WIDTH: u32 = 32;

/// Elements the ordinary FIFO of a ring holds: the mover moves elements as
/// they come, so it needs no whole frame.
pub(super) const RING_FIFO_DEPTH: u32 = 2;

/// The control registers of the ring of the top's port `ring`: its base
/// address, then [`tapa_ir::ring_registers`].
#[must_use]
pub(super) fn ring_registers(ring: &str) -> Vec<RingRegister> {
    let mut registers = vec![RingRegister {
        name: format!("{}_offset", sanitize_array_name(ring)),
        bits: AXI_ADDR_WIDTH,
        host_writes: true,
    }];
    registers.extend(tapa_ir::ring_registers(ring));
    registers
}

/// The net that holds while every frame released into the output ring of
/// the top's port `ring` is in memory: one of the top's `is_done` nets.
#[must_use]
fn drained_name(ring: &str) -> String {
    format!("{}_drained", sanitize_array_name(ring))
}

pub(super) fn drained_signals(rings: &[Ring]) -> impl Iterator<Item = String> + '_ {
    rings
        .iter()
        .filter(|ring| !ring.input)
        .map(|ring| drained_name(&ring.port))
}

/// Element width and storage of a ring's local channel. A PLIO has none.
pub(super) enum RingChannel {
    Frame(u32),
    Stream(u32),
}

/// Instantiate the ring movers in the top's argument order.
pub(super) fn instantiate_rings(
    task: &tapa_ir::Task,
    rings: &[Ring],
    mut module: Option<&mut tapa_rtl::mutation::MutableModule>,
    channels: &BTreeMap<&str, RingChannel>,
) -> Result<(), CodegenError> {
    for ring in rings {
        // The argument's frame channel, or for an AI Engine top's PL kernel
        // the argument's PLIO.
        let channel = channels.get(ring.port.as_str());
        let plio = channel.is_none().then(|| tapa_ir::ring_plio(&ring.port));
        let width = ring_width(task, ring, channel)?;
        let Some(mm) = module.as_deref_mut() else {
            continue;
        };
        let name = sanitize_array_name(&ring.port);
        super::m_axi::add_m_axi_ports_with_id_width(
            mm,
            &ring.port,
            width,
            AXI_ADDR_WIDTH,
            AXI_ID_WIDTH,
        )?;
        let bridge = format!("{name}_ring");
        let interface = Bridge::ring(ring.input, width, AXI_ADDR_WIDTH + LEN_WIDTH);
        interface.add_signals(mm, &bridge)?;
        let m_axi = format!("{M_AXI_PREFIX}{name}");
        mm.add_instance(interface.instance(
            &bridge,
            &format!("{bridge}_mmap"),
            &m_axi,
            &m_axi,
            AXI_ID_WIDTH,
            Expr::ident(HANDSHAKE_RST),
        ));
        let drained = drained_name(&ring.port);
        if !ring.input {
            mm.require_wire(&drained, 1)?;
        }
        let plain = matches!(channel, Some(RingChannel::Stream(_)));
        if let Some(plio) = &plio {
            super::fifos::add_plio_adapter(mm, plio, width, !ring.input)?;
        }
        let mut ports = vec![
            PortArg::signal("clk", HANDSHAKE_CLK),
            PortArg::signal("rst", HANDSHAKE_RST),
        ];
        for (register, port) in ring_registers(&ring.port).into_iter().zip([
            "base",
            "host_frames",
            "kernel_frames",
            "shape",
        ]) {
            mm.require_wire(&register.name, register.bits)?;
            ports.push(PortArg::signal(port, register.name));
        }
        let stream = plio.as_deref().unwrap_or(&name);
        ports.extend(stream_side("out", true, ring.input.then_some(stream)));
        ports.extend(stream_side("in", false, (!ring.input).then_some(stream)));
        // Only a local output ring counts its producer's releases. A PLIO
        // receives a separate frame count through `add_ring_count`.
        let (released, done) = if ring.input || plio.is_some() {
            (Expr::lit("1'b0"), Expr::lit(""))
        } else {
            let released = if plain {
                Expr::lit(format!("{name}_write & {name}_full_n"))
            } else {
                Expr::ident(frame_wire(
                    &ring.port,
                    ArgCategory::Oframes,
                    "_release_write",
                ))
            };
            (released, Expr::ident(&drained))
        };
        ports.push(PortArg::new("released", released));
        ports.push(PortArg::new("drained", done));
        ports.extend(interface.user_portargs(&bridge));
        mm.add_instance(
            ModuleInstance::new("frame_ring", format!("{name}_ring"))
                .with_params(ring_params(ring, width, plain))
                .with_ports(ports),
        );
        if plio.is_some() && !ring.input {
            add_ring_count(mm, ring, &drained)?;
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
    mm: &mut tapa_rtl::mutation::MutableModule,
    ring: &Ring,
    drained: &str,
) -> Result<(), CodegenError> {
    let count = tapa_ir::ring_count_plio(&ring.port);
    super::fifos::add_plio_adapter(mm, &count, 32, true)?;
    let [_, kernel_frames, _] = tapa_ir::ring_registers(&ring.port);
    let name = sanitize_array_name(&ring.port);
    let mut ports = vec![
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("rst", HANDSHAKE_RST),
        PortArg::new(
            "start",
            Expr::lit(format!("{HANDSHAKE_START} & {HANDSHAKE_IDLE}")),
        ),
        PortArg::signal("kernel_frames", kernel_frames.name),
    ];
    ports.extend(stream_side("count", false, Some(&count)));
    ports.push(PortArg::signal("ended", drained));
    mm.add_instance(
        ModuleInstance::new("ring_count", format!("{name}_ring_count")).with_ports(ports),
    );
    Ok(())
}

/// The bits of an element of `ring`: its channel's, or for an AI Engine
/// top's PL kernel its argument's.
fn ring_width(
    task: &tapa_ir::Task,
    ring: &Ring,
    channel: Option<&RingChannel>,
) -> Result<u32, CodegenError> {
    let width = match channel {
        Some(RingChannel::Frame(width) | RingChannel::Stream(width)) => *width,
        None if task.fifos.contains_key(&ring.port) => {
            return Err(CodegenError::FifoWidthUnresolved(ring.port.clone()));
        }
        None => task.port(&ring.port).map_or(0, |port| port.width),
    };
    if !(8..=512).contains(&width) || !width.is_power_of_two() {
        return Err(CodegenError::FrameChannel {
            fifo: ring.port.clone(),
            problem: format!(
                "a ring in device memory moves elements of 8 to 512 bits, a \
                 power of two, and this argument's are {width} bits"
            ),
        });
    }
    Ok(width)
}

/// A mover writes the input ring's stream or reads the output ring's.
/// Its opposite stream is idle. The count adapter has only a read side.
fn stream_side<'a>(
    prefix: &'static str,
    writes: bool,
    stream: Option<&'a str>,
) -> impl Iterator<Item = PortArg> + 'a {
    stream_ports(writes).iter().map(move |pin| {
        let suffix = pin.suffix;
        let port = format!("{prefix}{suffix}");
        match stream {
            Some(base) => PortArg::signal(port, format!("{base}{suffix}")),
            None => PortArg::new(port, super::idle_stream_pin(pin, PortDir::Input)),
        }
    })
}
