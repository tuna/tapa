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
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::VerilogModule;

use crate::instance_signals::InstanceSignals;
use crate::passes::async_mmap::{Bridge, MmapPins};
use crate::passes::frames::frame_wire;
use crate::passes::{
    async_mmap, child_memory_interface, m_axi, passthrough, resolve_peek_port_name,
    DirectAxiPipelinePlan,
};
use crate::rtl_state::MMapConnection;
use crate::state::ChildPorts;

/// Physical child interfaces, in the same port and channel order as the
/// validated M-AXI connection. Only shared buses need ID adaptation.
pub(super) type ChildMmaps<'a> = BTreeMap<&'a str, Vec<ChildMmap<'a>>>;

pub(super) struct ChildMmap<'a> {
    parent: &'a str,
    interface: String,
    prefix: String,
    data_width: u32,
    shared_ids: Option<(u32, u32)>,
}

pub(super) fn child_mmaps<'a>(
    connections: &'a BTreeMap<String, MMapConnection>,
    plan: Option<&DirectAxiPipelinePlan>,
) -> BTreeMap<&'a str, ChildMmaps<'a>> {
    let pipelines: BTreeMap<_, _> = plan
        .into_iter()
        .flat_map(DirectAxiPipelinePlan::child_wire_prefixes)
        .collect();
    let mut children = BTreeMap::new();
    for (parent, conn) in connections {
        for (index, (slave, channel)) in conn.slaves().enumerate() {
            let shared = conn.needs_crossbar();
            let prefix = if shared {
                m_axi::crossbar_slave_prefix(parent, index)
            } else {
                pipelines
                    .get(parent.as_str())
                    .map_or_else(|| m_axi::wire_prefix(parent), |s| (*s).to_owned())
            };
            children
                .entry(slave.instance.as_str())
                .or_insert_with(ChildMmaps::new)
                .entry(&slave.port)
                .or_default()
                .push(ChildMmap {
                    parent,
                    interface: child_memory_interface(&slave.port, channel),
                    prefix,
                    data_width: conn.geometry.data_width(),
                    shared_ids: shared.then_some((conn.slave_id_width(), slave.id_width)),
                });
        }
    }
    children
}

impl ChildMmap<'_> {
    pub(super) fn add_bridge(
        &self,
        module: &mut MutableModule,
        bridge: &Bridge,
        reset: &Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let base = async_mmap::bridge_base_from_m_axi_prefix(&self.prefix);
        // Shared memories have one bridge per slave. Direct memories keep
        // the floorplanned name and bypass the pipeline for pruned channels.
        let bus = if self.shared_ids.is_some() {
            base
        } else {
            self.parent
        };
        bridge.add_signals(module, base)?;
        module.add_instance(
            bridge.instance(
                base,
                &tapa_ir::async_mmap_bridge_instance_name(bus),
                &self.prefix,
                &m_axi::wire_prefix(bus),
                self.shared_ids
                    .map_or(tapa_protocol::AXI_ID_WIDTH, |(wire, _)| wire),
                reset.clone(),
            ),
        );
        Ok(())
    }

    pub(super) fn pad_ids(&self, module: &mut MutableModule) {
        if let Some((wire, child)) = self.shared_ids {
            m_axi::pad_slave_ids(module, &self.prefix, wire, child);
        }
    }
}

/// One invocation with its borrowed bindings and RTL signals.
pub(super) struct ChildInstance<'a> {
    pub child_name: &'a str,
    pub sig: &'a InstanceSignals,
    pub ports: Option<&'a ChildPorts<'a>>,
    pub args: &'a BTreeMap<String, Arg>,
}

/// Only a stream forwarded through an upper task can expose separate
/// peek ports. A FIFO and a kernel input present one front element.
#[derive(Clone, Copy)]
pub(super) enum StreamSource<'a> {
    Fifo,
    Kernel(&'a VerilogModule),
    Forwarded(&'a VerilogModule),
}

impl ChildInstance<'_> {
    pub(super) fn build<'a, 'p>(
        &self,
        mmaps: &'a ChildMmaps<'a>,
        source: impl Fn(&str) -> StreamSource<'p>,
        mut view_frame: impl FnMut(&str) -> Option<u32>,
        reset_n: Expr,
    ) -> (ModuleInstance, Vec<(&'a ChildMmap<'a>, Bridge)>) {
        let mut bridges = Vec::new();
        let instance_name = self.sig.instance_name();
        let mut port_args = Vec::new();

        // Clock and reset
        port_args.push(passthrough(HANDSHAKE_CLK));
        port_args.push(PortArg::new(HANDSHAKE_RST_N, reset_n));

        // Handshake signals from InstanceSignals
        port_args.extend(self.sig.instance_portargs());

        // Argument port bindings
        for (child_port, arg) in self.args {
            // An upper stream port carrying a frame view below it binds like the view itself.
            let cat = if view_frame(child_port).is_some() {
                if arg.cat.is_input_stream() {
                    ArgCategory::Iframes
                } else {
                    ArgCategory::Oframes
                }
            } else {
                arg.cat
            };
            match (cat, arg.name()) {
                (ArgCategory::Scalar, _) => {
                    let pin = self
                        .ports
                        .and_then(|ports| ports.scalar(child_port))
                        .map_or(child_port, |port| &port.name);
                    port_args.push(PortArg::new(pin, self.sig.expr(child_port)));
                }
                // Non-scalar arguments need a named parent wire.
                (_, None) => {}
                (
                    ArgCategory::Istream
                    | ArgCategory::Istreams
                    | ArgCategory::Ostream
                    | ArgCategory::Ostreams
                    | ArgCategory::Iframes
                    | ArgCategory::Oframes,
                    Some(parent),
                ) => add_stream_portargs(
                    &mut port_args,
                    child_port,
                    parent,
                    cat,
                    source(parent),
                    self.ports,
                ),
                (ArgCategory::Mmap | ArgCategory::AsyncMmap, Some(_)) => {
                    for binding in &mmaps[child_port.as_str()] {
                        if let Some(bridge) =
                            binding.connect(&mut port_args, self.sig, cat, self.ports)
                        {
                            bridges.push((binding, bridge));
                        }
                    }
                }
            }
        }

        (
            ModuleInstance::new(self.child_name, instance_name).with_ports(port_args),
            bridges,
        )
    }
}

fn add_stream_portargs(
    port_args: &mut Vec<PortArg>,
    child: &str,
    parent: &str,
    cat: ArgCategory,
    source: StreamSource<'_>,
    child_rtl: Option<&ChildPorts<'_>>,
) {
    let base = sanitize_array_name(parent);
    let output = cat.is_output_stream();
    if cat.is_frames() {
        // A local frame view binds to a channel of banks. A passthrough
        // forwards the view's wires from a channel higher up the graph.
        let child = sanitize_array_name(child);
        for &(suffix, _, _) in frame_signals(output) {
            let signal = if matches!(source, StreamSource::Fifo) {
                frame_wire(parent, cat, suffix)
            } else {
                format!("{base}{suffix}")
            };
            port_args.push(PortArg::signal(format!("{child}{suffix}"), signal));
        }
        return;
    }

    let peek_port = |suffix: &str| {
        child_rtl?
            .stream(child, suffix, true)
            .map(|p| p.name.clone())
    };
    for pin in stream_ports(output) {
        let suffix = pin.suffix;
        let signal = match source {
            StreamSource::Fifo => format!("{base}{suffix}"),
            StreamSource::Kernel(module) | StreamSource::Forwarded(module) => {
                stream_signal(module.get_port_of(parent, suffix), parent, suffix)
            }
        };
        port_args.push(PortArg::signal(
            stream_signal(
                child_rtl.and_then(|ports| ports.stream(child, suffix, false)),
                child,
                suffix,
            ),
            &signal,
        ));
        if !output && pin.direction == PortDir::Input {
            if let Some(port) = peek_port(suffix) {
                let peek = match source {
                    StreamSource::Forwarded(module) => {
                        resolve_peek_port_name(module, parent, suffix)
                    }
                    StreamSource::Fifo | StreamSource::Kernel(_) => None,
                }
                .unwrap_or(signal);
                port_args.push(PortArg::signal(port, peek));
            }
        }
    }
    // HLS can emit the unified stream's input-only peek member for an
    // ostream, which cannot use it.
    if output {
        if let Some(port) = peek_port("") {
            port_args.push(PortArg::new(port, Expr::lit("'d0")));
        }
    }
}

/// Resolve a stream port against the parsed module, falling back to the
/// scalar-stream spelling when the module is unavailable or has no such port.
fn stream_signal(port: Option<&tapa_rtl::port::Port>, name: &str, suffix: &str) -> String {
    port.map_or_else(
        || stream_port_name(&sanitize_array_name(name), suffix),
        |p| p.name.clone(),
    )
}

impl ChildMmap<'_> {
    fn connect(
        &self,
        port_args: &mut Vec<PortArg>,
        instance: &InstanceSignals,
        category: ArgCategory,
        child_rtl: Option<&ChildPorts<'_>>,
    ) -> Option<Bridge> {
        let child_port = &self.interface;
        let offset_sig = instance.offset(child_port);
        let signal = |port: &AxiPort| {
            PortArg::new(
                format!("m_axi_{child_port}{}", port.suffix),
                m_axi::slave_signal(&self.prefix, port, self.shared_ids),
            )
        };
        match MmapPins::resolve(child_rtl, child_port, category) {
            MmapPins::Direct(offset) => {
                port_args.push(PortArg::signal(offset, offset_sig));
                port_args.extend(m_axi_compact_ports().map(signal));
            }
            MmapPins::Partial(pins) => {
                port_args.extend(
                    pins.into_iter()
                        .filter_map(|(entry, pin)| pin.map(|_| signal(entry))),
                );
            }
            MmapPins::Fifo => {
                let module = child_rtl?;
                let base = async_mmap::bridge_base_from_m_axi_prefix(&self.prefix);
                return async_mmap::connect_child(
                    module,
                    child_port,
                    base,
                    &offset_sig,
                    self.data_width,
                    port_args,
                );
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
