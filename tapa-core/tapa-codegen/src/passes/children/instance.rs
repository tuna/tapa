//! Child `ModuleInstance` assembly: handshake, scalar, stream, and mmap
//! port-arg wiring for one child task instance.

use std::collections::HashMap;

use tapa_ir::port::{rtl_array_name, sanitize_array_name, ArgCategory};
use tapa_ir::task::{Invocation, TaskLevel};
use tapa_protocol::{
    frame_signals, m_axi_compact_ports, stream_port_name, stream_ports, AxiPort, FrameSignal,
    PortDir, HANDSHAKE_CLK, HANDSHAKE_RST_N,
};
use tapa_rtl::builder::{Expr, ModuleInstance, PortArg};
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::Port;

use crate::instance_signals::InstanceSignals;

use crate::passes::frames::frame_wire;
use crate::passes::{async_mmap, m_axi, passthrough, PrivateStream, WireNames};
use crate::rtl_state::Connections;
use crate::state::{memory_lanes, ModulePorts};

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

impl<'rtl> ChildInstance<'_, 'rtl> {
    pub(super) fn build(
        &self,
        parent: &mut Declarations<'_>,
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
                let pin = ModulePorts::scalar_name(self.ports, port.into());
                ports.push(PortArg::signal(pin, self.sig.scalar_name(port)));
            } else if let Some(wire) = arg.name() {
                if arg.cat.is_mmap_like() {
                    self.connect_memory(parent, &mut ports, port, wire, &bridge_reset)?;
                } else {
                    self.connect_stream(parent, &mut ports, port, wire, arg.cat)?;
                }
            }
        }
        Ok(ModuleInstance::new(child, self.sig.instance_name()).with_ports(ports))
    }

    fn connect_stream(
        &self,
        module: &mut Declarations<'_>,
        port_args: &mut Vec<PortArg>,
        child: &str,
        parent: &str,
        cat: ArgCategory,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let output = cat.is_output_stream();
        let binding = self.wires.bindings.get(parent);
        let view = match binding.and_then(|f| f.frame) {
            Some(frame) if output => frame.producer_view,
            Some(frame) => frame.consumer_view,
            None => false,
        };
        let fifo = self.wires.streams.get(parent);
        let source = self.parent.filter(|_| fifo.is_none());
        let parent = fifo.map_or(parent, |name| &name.stream);
        if cat.is_frames() && !view {
            return Err(tapa_rtl::BuilderError::MissingPort {
                module: self.call.0.to_owned(),
                name: child.to_owned(),
            });
        }
        if view {
            // A local frame view binds to a channel of banks. A passthrough
            // forwards the view's wires from a channel higher up the graph.
            let child = rtl_array_name(child);
            let base = match source {
                None => frame_wire(&rtl_array_name(parent), output, "").concat(),
                Some(_) => sanitize_array_name(parent),
            };
            let width = fifo
                .map(PrivateStream::payload_width)
                .or_else(|| Some(binding?.port?.width));
            // A relay replaces its old FIFO pins. Only the leaf's
            // declarations describe the physical memory interface.
            let leaf = self
                .ports
                .filter(|m| m.task.is_none_or(|t| t.level == TaskLevel::Lower));
            for &(suffix, dir, signal) in frame_signals(output) {
                let port = [child.as_ref(), suffix].concat();
                if let Some((module, pin)) = leaf.and_then(|m| Some((m, m.pin(&port)?))) {
                    let required = match signal {
                        FrameSignal::Address => None,
                        FrameSignal::Data => width,
                        FrameSignal::Bit | FrameSignal::Bank => Some(signal.width(0, 0)),
                    };
                    module.check_pin(pin, dir, required, false)?;
                }
                port_args.push(PortArg::signal(port, [base.as_str(), suffix].concat()));
            }
            return Ok(());
        }

        // A declared FIFO includes the EoT bit. An unlisted external
        // binding starts with the first resolved data pin instead.
        let declared = binding.filter(|b| b.definition.is_some());
        let data_width = fifo
            .map(|f| f.width)
            .or_else(|| tapa_protocol::stream_data_wire_width(declared?.port?.width));
        // Select each physical group once, retaining the first resolved
        // width across the two endpoints and their optional peek inputs.
        let group = |module: Option<&ModulePorts<'rtl>>, name: &str, peek| {
            module
                .map(|m| m.stream(name, output, peek))
                .unwrap_or_default()
        };
        let parent_pins = group(source, parent, false);
        let child_pins = group(self.ports, child, false);
        let peek = group(self.ports, child, true);
        let forwarded =
            std::cell::LazyCell::new(|| group(source.filter(|_| !self.wires.top), parent, true));
        for (i, pin) in stream_ports(output).iter().enumerate() {
            let suffix = pin.suffix;
            let mut width = if pin.is_data { data_width } else { Some(1) };
            let mut bind = |module: Option<&ModulePorts<'rtl>>, p: Option<&'rtl Port>, required| {
                let (module, p) = match (module, p, required) {
                    (Some(m), Some(p), _) => (m, p),
                    (Some(m), None, Some(name)) => return Err(m.missing_stream_pin(name, suffix)),
                    _ => return Ok(None),
                };
                width = module.check_pin(p, pin.direction, width, false)?.or(width);
                Ok(Some(p.name.as_str()))
            };
            let primary = bind(source, parent_pins[i], Some(parent))?;
            let port = bind(self.ports, child_pins[i], Some(child))?.map_or_else(
                || stream_port_name(&rtl_array_name(child), suffix),
                str::to_owned,
            );
            let signal = if let Some(wire) = primary {
                crate::passes::fifos::bind_pin(module, wire, *pin, data_width)?;
                wire.to_owned()
            } else {
                [&rtl_array_name(parent), suffix].concat()
            };
            let extra = match (output, pin.direction, peek[i]) {
                (false, PortDir::Input, Some(p)) => {
                    bind(self.ports, Some(p), None)?;
                    let wire = bind(source, forwarded[i], None)?.unwrap_or(&signal);
                    Some(PortArg::signal(&p.name, wire))
                }
                _ => None,
            };
            port_args.push(PortArg::signal(port, signal));
            port_args.extend(extra);
        }
        if let (true, Some(module), Some(pin)) = (output, self.ports, peek[0]) {
            module.unused_peek(pin, Some(port_args))?;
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
        let bus: &str = &ModulePorts::memory(self.parent, wire);
        let pipelined = self.pipelines.get(wire).copied();
        let formal = ModulePorts::memory(self.ports, port);
        let lanes = memory_lanes(&formal, slave.channels());
        for ((channel, interface), index) in lanes.zip(slave.first..) {
            let direct = if conn.needs_crossbar() {
                self.wires.slave(bus, index)
            } else {
                m_axi::master_pin(bus, "")
            };
            let prefix = pipelined.unwrap_or(&direct);
            let offset = self.sig.offset(&interface);
            let source = (self.parent, self.wires.control_s_axi);
            let (child_port, address) =
                conn.master(slave, channel, self.ports, &interface, source)?;
            let signal = |pin: &AxiPort| {
                PortArg::new(
                    m_axi::master_pin(child_port, pin.suffix),
                    m_axi::slave_signal(parent, prefix, pin, conn.slave_id_width, slave.id_widths),
                )
            };
            if let Some(address) = address {
                port_args.push(PortArg::signal(address, offset));
                port_args.extend(m_axi_compact_ports().map(signal));
            } else if slave.declared != 0 {
                let present = m_axi::compact_pins()
                    .filter_map(|(bit, pin)| (slave.declared & bit != 0).then_some(pin));
                port_args.extend(present.map(signal));
            } else if let Some(module) = self.ports {
                let wires = async_mmap::bridge_wires(prefix, &self.wires.prefix);
                if let Some(bridge) = async_mmap::Bridge::from_fifo(
                    module,
                    child_port,
                    conn.bus_width,
                    Some((&wires, &offset, port_args)),
                )? {
                    let name = if conn.needs_crossbar() { &direct } else { bus };
                    bridge.instantiate(
                        parent,
                        &wires,
                        &direct,
                        Some((prefix, conn.slave_id_width)),
                        tapa_ir::async_mmap_bridge_instance_name(name),
                        reset.clone(),
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
