//! Child `ModuleInstance` assembly: handshake, scalar, stream, and mmap
//! port-arg wiring for one child task instance.

use std::collections::BTreeMap;

use tapa_ir::port::ArgCategory;
use tapa_ir::Arg;
use tapa_protocol::{
    frame_signals, m_axi_compact_ports, stream_port_name, stream_ports, AxiPort, PortDir,
    HANDSHAKE_CLK, HANDSHAKE_RST_N,
};
use tapa_rtl::builder::{Expr, ModuleInstance, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::Declarations;

use crate::instance_signals::InstanceSignals;
use crate::passes::async_mmap::MmapPins;
use crate::passes::frames::frame_wire;
use crate::passes::{async_mmap, child_memory_interface, m_axi, passthrough, unused_peek};
use crate::rtl_state::MMapConnection;
use crate::state::ModulePorts;

/// Physical child interfaces, in the same port and channel order as the
/// validated M-AXI connection. Only shared buses need ID adaptation.
pub(super) struct ChildMmap<'a> {
    parent: &'a str,
    interface: String,
    prefix: String,
    data_width: u32,
    shared_ids: Option<(u32, u32)>,
}

/// The memory plan groups `Task::arguments` in invocation and port order.
/// Consume that same order, advancing one port and its channels at a time.
pub(super) fn child_memory_lanes<'a>(
    conn: &'a MMapConnection,
    direct: Option<&'a str>,
    (port, channel): &mut (usize, usize),
    expected: (&str, &str),
) -> impl Iterator<Item = ChildMmap<'a>> {
    let slave = &conn.slave_ports()[*port];
    assert_eq!(
        (slave.instance.as_str(), slave.port.as_str()),
        expected,
        "memory planning and child wiring must follow the same argument order"
    );
    let first = *channel;
    *port += 1;
    *channel += slave.channels.unwrap_or(1) as usize;
    let parent = conn.arg_name.as_str();
    let shared_ids = conn
        .needs_crossbar()
        .then_some((conn.slave_id_width(), slave.id_width));
    (first..)
        .zip(crate::rtl_state::child_memory_channels(slave.channels))
        .map(move |(index, channel)| ChildMmap {
            parent,
            interface: child_memory_interface(&slave.port, channel),
            prefix: if shared_ids.is_some() {
                m_axi::crossbar_slave_prefix(parent, index)
            } else {
                direct.map_or_else(|| m_axi::wire_prefix(parent), str::to_owned)
            },
            data_width: conn.bus_width,
            shared_ids,
        })
}

/// One invocation with its borrowed bindings and RTL signals.
pub(super) struct ChildInstance<'a, 'rtl> {
    pub child_name: &'a str,
    pub sig: &'a InstanceSignals<'a>,
    pub ports: Option<&'a ModulePorts<'rtl>>,
    pub args: &'a BTreeMap<String, Arg>,
}

/// Only a stream forwarded through an upper task can expose separate
/// peek ports. A FIFO and a kernel input present one front element.
pub(super) enum StreamSource<'a, 'rtl> {
    Fifo(String),
    Kernel(&'a ModulePorts<'rtl>),
    Forwarded(&'a ModulePorts<'rtl>),
}

impl<'a, 'rtl> ChildInstance<'a, 'rtl> {
    pub(super) fn build<'m, I: IntoIterator<Item = ChildMmap<'m>>>(
        &self,
        parent: &mut Declarations<'_>,
        mut mmaps: impl FnMut(&str, &'a str) -> I,
        source: impl Fn(&str, bool) -> StreamSource<'a, 'rtl>,
        mut view_frame: impl FnMut(&str) -> bool,
        (reset_n, bridge_reset): (Expr, Expr),
    ) -> Result<ModuleInstance, tapa_rtl::BuilderError> {
        let mut ports = vec![
            passthrough(HANDSHAKE_CLK),
            PortArg::new(HANDSHAKE_RST_N, reset_n),
        ];
        ports.extend(self.sig.instance_portargs());
        for (port, arg) in self.args {
            if arg.cat.is_scalar() {
                let pin = self.ports.and_then(|p| p.scalar_name(port)).unwrap_or(port);
                ports.push(PortArg::signal(pin, self.sig.scalar_name(port)));
            } else if let Some(wire) = arg.name() {
                if arg.cat.is_mmap_like() {
                    for binding in mmaps(port, wire) {
                        binding.connect(parent, &mut ports, self, arg.cat, &bridge_reset)?;
                    }
                } else {
                    // Upper streams may forward frame views.
                    let frame = arg.cat.is_frames() || view_frame(port);
                    add_stream_portargs(
                        &mut ports,
                        port,
                        wire,
                        arg.cat,
                        &source(wire, frame),
                        self.ports,
                        frame,
                    );
                }
            }
        }
        Ok(ModuleInstance::new(self.child_name, self.sig.instance_name()).with_ports(ports))
    }
}

fn add_stream_portargs(
    port_args: &mut Vec<PortArg>,
    child: &str,
    parent: &str,
    cat: ArgCategory,
    source: &StreamSource<'_, '_>,
    child_rtl: Option<&ModulePorts<'_>>,
    frames: bool,
) {
    let output = cat.is_output_stream();
    if frames {
        // A local frame view binds to a channel of banks. A passthrough
        // forwards the view's wires from a channel higher up the graph.
        let child = sanitize_array_name(child);
        let base = match source {
            StreamSource::Fifo(fifo) => frame_wire(&sanitize_array_name(fifo), output, ""),
            StreamSource::Kernel(_) | StreamSource::Forwarded(_) => sanitize_array_name(parent),
        };
        for &(suffix, ..) in frame_signals(output) {
            port_args.push(PortArg::signal(
                format!("{child}{suffix}"),
                format!("{base}{suffix}"),
            ));
        }
        return;
    }

    for pin in stream_ports(output) {
        let suffix = pin.suffix;
        let signal = match source {
            StreamSource::Fifo(base) => format!("{base}{suffix}"),
            StreamSource::Kernel(module) | StreamSource::Forwarded(module) => {
                stream_signal(Some(module), parent, suffix)
            }
        };
        port_args.push(PortArg::signal(
            stream_signal(child_rtl, child, suffix),
            &signal,
        ));
        if !output && pin.direction == PortDir::Input {
            if let Some(port) = child_rtl.and_then(|rtl| rtl.stream(child, suffix, true)) {
                let peek = match source {
                    StreamSource::Forwarded(module) => {
                        module.stream(parent, suffix, true).map(|p| p.name.clone())
                    }
                    StreamSource::Fifo(_) | StreamSource::Kernel(_) => None,
                }
                .unwrap_or(signal);
                port_args.push(PortArg::signal(&port.name, peek));
            }
        }
    }
    if let (true, Some(module)) = (output, child_rtl) {
        if let Some(pin) = module.stream(child, "", true) {
            port_args.push(unused_peek(module, pin));
        }
    }
}

/// Resolve a stream port against the parsed module, falling back to the
/// scalar-stream spelling when the module is unavailable or has no such port.
fn stream_signal(ports: Option<&ModulePorts<'_>>, name: &str, suffix: &str) -> String {
    ports
        .and_then(|p| p.stream(name, suffix, false))
        .map_or_else(
            || stream_port_name(&sanitize_array_name(name), suffix),
            |p| p.name.clone(),
        )
}

impl ChildMmap<'_> {
    fn connect(
        &self,
        parent: &mut Declarations<'_>,
        port_args: &mut Vec<PortArg>,
        child: &ChildInstance<'_, '_>,
        category: ArgCategory,
        reset: &Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let offset_sig = child.sig.offset(&self.interface);
        let (child_port, pins) = MmapPins::resolve(child.ports, &self.interface, category);
        let signal = |port: &AxiPort| {
            PortArg::new(
                format!("m_axi_{child_port}{}", port.suffix),
                m_axi::slave_signal(&self.prefix, port, self.shared_ids),
            )
        };
        match pins {
            MmapPins::Direct(offset) => {
                port_args.push(PortArg::signal(offset, offset_sig));
                port_args.extend(m_axi_compact_ports().map(signal));
            }
            MmapPins::Partial(pins) => port_args.extend(pins.into_iter().map(signal)),
            MmapPins::Fifo => {
                let Some(module) = child.ports else {
                    return Ok(());
                };
                let base = async_mmap::bridge_base_from_m_axi_prefix(&self.prefix);
                if let Some(bridge) = async_mmap::connect_child(
                    module,
                    child_port,
                    base,
                    &offset_sig,
                    self.data_width,
                    port_args,
                ) {
                    // Shared slaves own a bridge each. Direct bridges keep the
                    // top port's identity even when their wires are routed.
                    let (bus, width) = self
                        .shared_ids
                        .map_or((self.parent, tapa_protocol::AXI_ID_WIDTH), |(wire, _)| {
                            (base, wire)
                        });
                    bridge.instantiate(
                        parent,
                        base,
                        bus,
                        Some((&self.prefix, width)),
                        reset.clone(),
                    )?;
                }
            }
        }
        if let (Some(_), Some((wire, child))) = (child.ports, self.shared_ids) {
            m_axi::pad_slave_ids(parent, &self.prefix, wire, child);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
