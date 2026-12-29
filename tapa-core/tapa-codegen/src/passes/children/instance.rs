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

impl ModulePorts<'_> {
    fn check_stream_width(
        &self,
        pin: &str,
        name: &str,
        suffix: &str,
        width: Option<u32>,
    ) -> Result<Option<u32>, tapa_rtl::BuilderError> {
        let bits = self.pin_width(pin);
        if let Some((required, actual)) = width.zip(bits).filter(|(a, b)| a != b) {
            return Err(tapa_rtl::BuilderError::ConflictingDeclaration {
                module: self.module.name.clone(),
                existing: format!("{pin} (width {actual})"),
                required: format!("{name}{suffix} (width {required})"),
            });
        }
        Ok(width.or(bits))
    }
}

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
                    self.connect_stream(&mut ports, port, wire, arg.cat)?;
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
                .map(|f| f.width - 1)
                .or_else(|| Some(binding?.port?.width));
            for &(suffix, _, signal) in frame_signals(output) {
                let port = [child.as_ref(), suffix].concat();
                if signal == tapa_protocol::FrameSignal::Data {
                    if let Some(module) = self.ports {
                        module.check_stream_width(&port, &child, suffix, width)?;
                    }
                }
                port_args.push(PortArg::signal(port, [base.as_str(), suffix].concat()));
            }
            return Ok(());
        }

        for pin in stream_ports(output) {
            let suffix = pin.suffix;
            // A forwarded lane has no private wire. Its first measured
            // width constrains every other pin, including the peek.
            let mut width = if pin.is_data {
                fifo.map(|f| f.width)
            } else {
                Some(1)
            };
            let mut bind = |module: Option<&ModulePorts<'_>>, name: &str, peek: bool| {
                let Some(module) = module else {
                    return Ok(None);
                };
                let p = match module.stream(name, suffix, peek) {
                    Some(p) if p.direction == pin.direction.into() => p,
                    None if peek => return Ok(None),
                    _ => {
                        return Err(tapa_rtl::BuilderError::MissingPort {
                            module: module.module.name.clone(),
                            name: format!("{name}{suffix}"),
                        })
                    }
                };
                width = module.check_stream_width(&p.name, name, suffix, width)?;
                Ok(Some(p.name.clone()))
            };
            let signal = bind(source, parent, false)?
                .unwrap_or_else(|| format!("{}{suffix}", rtl_array_name(parent)));
            let port = bind(self.ports, child, false)?
                .unwrap_or_else(|| stream_port_name(&rtl_array_name(child), suffix));
            port_args.push(PortArg::signal(port, &signal));
            if !output && pin.direction == PortDir::Input {
                if let Some(port) = bind(self.ports, child, true)? {
                    let peek =
                        bind(source.filter(|_| !self.wires.top), parent, true)?.unwrap_or(signal);
                    port_args.push(PortArg::signal(port, peek));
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
        let pipelined = self.pipelines.get(wire).copied();
        let channels = child_memory_channels(slave.channels());
        for (channel, index) in channels.zip(slave.first..) {
            let direct = if conn.needs_crossbar() {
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
                    m_axi::slave_signal(parent, prefix, pin, conn.slave_id_width, slave.id_widths),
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
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
