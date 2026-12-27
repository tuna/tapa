//! Child `ModuleInstance` assembly: handshake, scalar, stream, and mmap
//! port-arg wiring for one child task instance.

use std::collections::HashMap;

use tapa_ir::port::{rtl_array_name, sanitize_array_name, ArgCategory};
use tapa_ir::task::Invocation;
use tapa_protocol::{
    frame_signals, m_axi_compact_ports, stream_port_name, stream_ports, AxiPort, PortDir,
    HANDSHAKE_CLK, HANDSHAKE_RST_N,
};
use tapa_rtl::builder::{Expr, ModuleInstance, PortArg};
use tapa_rtl::mutation::Declarations;

use crate::instance_signals::InstanceSignals;
use crate::passes::async_mmap::MmapPins;
use crate::passes::frames::frame_wire;
use crate::passes::{
    async_mmap, child_memory_interface, m_axi, passthrough, unused_peek, WireNames,
};
use crate::rtl_state::{child_memory_channels, Connections};
use crate::state::ModulePorts;

/// One invocation with its borrowed bindings and RTL signals.
pub(super) struct ChildInstance<'a, 'rtl> {
    pub call: Invocation<'a>,
    pub sig: &'a InstanceSignals<'a>,
    pub ports: Option<&'a ModulePorts<'rtl>>,
    pub parent: Option<&'a ModulePorts<'rtl>>,
    pub wires: &'a WireNames<'a>,
    pub connections: &'a Connections<'a>,
    pub pipelines: &'a HashMap<&'a str, &'a str>,
}

impl ChildInstance<'_, '_> {
    pub(super) fn build(
        &self,
        parent: &mut Declarations<'_>,
        mut view_frame: impl FnMut(&str) -> bool,
        (reset_n, bridge_reset): (Expr, Expr),
    ) -> Result<ModuleInstance, tapa_rtl::BuilderError> {
        let mut ports = vec![
            passthrough(HANDSHAKE_CLK),
            PortArg::new(HANDSHAKE_RST_N, reset_n),
        ];
        ports.extend(self.sig.instance_portargs());
        let (child, _, call) = self.call;
        for (port, arg) in &call.args {
            if arg.cat.is_scalar() {
                let pin = self.ports.and_then(|p| p.scalar_name(port)).unwrap_or(port);
                ports.push(PortArg::signal(pin, self.sig.scalar_name(port)));
            } else if let Some(wire) = arg.name() {
                if arg.cat.is_mmap_like() {
                    self.connect_memory(parent, &mut ports, port, wire, &bridge_reset)?;
                } else {
                    // Upper streams may forward frame views.
                    let frame = arg.cat.is_frames() || view_frame(port);
                    self.connect_stream(&mut ports, port, wire, arg.cat, frame)?;
                }
            }
        }
        Ok(ModuleInstance::new(child, self.sig.instance_name()).with_ports(ports))
    }

    fn connect_stream(
        &self,
        port_args: &mut Vec<PortArg>,
        child: &str,
        parent: &str,
        cat: ArgCategory,
        frames: bool,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let output = cat.is_output_stream();
        let fifo = self.wires.streams.get(parent);
        let source = self.parent.filter(|_| fifo.is_none());
        let parent = fifo.map_or(parent, |name| &name.stream);
        if frames {
            // A local frame view binds to a channel of banks. A passthrough
            // forwards the view's wires from a channel higher up the graph.
            let child = rtl_array_name(child);
            let base = match source {
                None => frame_wire(&rtl_array_name(parent), output, "").concat(),
                Some(_) => sanitize_array_name(parent),
            };
            for &(suffix, ..) in frame_signals(output) {
                port_args.push(PortArg::signal(
                    [child.as_ref(), suffix].concat(),
                    [base.as_str(), suffix].concat(),
                ));
            }
            return Ok(());
        }

        for pin in stream_ports(output) {
            let suffix = pin.suffix;
            let signal = match source {
                None => format!("{}{suffix}", rtl_array_name(parent)),
                Some(module) => stream_signal(Some(module), parent, pin)?,
            };
            port_args.push(PortArg::signal(
                stream_signal(self.ports, child, pin)?,
                &signal,
            ));
            if !output && pin.direction == PortDir::Input {
                if let Some(port) = self.ports.and_then(|rtl| rtl.stream(child, suffix, true)) {
                    // A forwarded stream can carry a distinct peek group. A kernel
                    // input or local FIFO presents the same front element to both.
                    let peek = source
                        .filter(|_| !self.wires.top)
                        .and_then(|module| module.stream(parent, suffix, true))
                        .map_or(signal, |p| p.name.clone());
                    port_args.push(PortArg::signal(&port.name, peek));
                }
            }
        }
        if let (true, Some(module)) = (output, self.ports) {
            if let Some(pin) = module.stream(child, "", true) {
                port_args.push(unused_peek(module, pin));
            }
        }
        Ok(())
    }

    /// A direct bridge retains its public bus for idle channels even
    /// when the active lanes are pipelined. Shared lanes each own a bridge.
    fn connect_memory(
        &self,
        parent: &mut Declarations<'_>,
        port_args: &mut Vec<PortArg>,
        port: &str,
        wire: &str,
        reset: &Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let conn = &self.connections[wire];
        let slave = conn.slave(self.call, port);
        let bus = conn.arg_name.as_ref();
        let shared_ids = conn
            .needs_crossbar()
            .then_some((conn.slave_id_width, slave.id_width));
        let pipelined = self.pipelines.get(wire).copied();
        let channels = child_memory_channels(slave.channels());
        for (channel, index) in channels.zip(slave.first..) {
            let direct = if shared_ids.is_some() {
                self.wires.slave(bus, index)
            } else {
                m_axi::wire_prefix(bus)
            };
            let prefix = pipelined.unwrap_or(&direct);
            let interface = child_memory_interface(self.ports, port, channel);
            let offset = self.sig.offset(&interface);
            let (child_port, pins) =
                MmapPins::resolve(self.ports, &interface, slave.binding.argument.cat);
            let signal = |pin: &AxiPort| {
                PortArg::new(
                    m_axi::master_pin(child_port, pin.suffix),
                    m_axi::slave_signal(prefix, pin, shared_ids),
                )
            };
            match pins {
                MmapPins::Direct(address) => {
                    port_args.push(PortArg::signal(address, offset));
                    port_args.extend(m_axi_compact_ports().map(signal));
                }
                MmapPins::Partial(pins) => port_args.extend(pins.into_iter().map(signal)),
                MmapPins::Fifo => {
                    let Some(module) = self.ports else {
                        continue;
                    };
                    let wires = async_mmap::bridge_wires(prefix, &self.wires.prefix);
                    if let Some(bridge) = async_mmap::connect_child(
                        module,
                        child_port,
                        &wires,
                        &offset,
                        conn.bus_width,
                        port_args,
                    ) {
                        let (name, width) = match shared_ids {
                            Some((width, _)) => (direct.as_str(), width),
                            None => (bus, tapa_protocol::AXI_ID_WIDTH),
                        };
                        bridge.instantiate(
                            parent,
                            &wires,
                            &direct,
                            Some((prefix, width)),
                            tapa_ir::async_mmap_bridge_instance_name(name),
                            reset.clone(),
                        )?;
                    }
                }
            }
            if let (Some(_), Some((wire, child))) = (self.ports, shared_ids) {
                m_axi::pad_slave_ids(parent, prefix, wire, child);
            }
        }
        Ok(())
    }
}

/// Only synthesize a name if the module is unavailable.
fn stream_signal(
    ports: Option<&ModulePorts<'_>>,
    name: &str,
    pin: &tapa_protocol::StreamPort,
) -> Result<String, tapa_rtl::BuilderError> {
    let Some(module) = ports else {
        return Ok(stream_port_name(&rtl_array_name(name), pin.suffix));
    };
    match module.stream(name, pin.suffix, false) {
        Some(p) if p.direction == pin.direction.into() => Ok(p.name.clone()),
        _ => Err(tapa_rtl::BuilderError::MissingPort {
            module: module.module.name.clone(),
            name: format!("{name}{}", pin.suffix),
        }),
    }
}

#[cfg(test)]
mod tests;
