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

use crate::instance_signals::InstanceSignals;
use crate::passes::async_mmap::{Bridge, MmapPins};
use crate::passes::frames::frame_wire;
use crate::passes::{
    async_mmap, child_memory_interface, m_axi, passthrough, DirectAxiPipelinePlan,
};
use crate::rtl_state::MMapConnection;
use crate::state::ModulePorts;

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
    fn add_bridge(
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
}

/// One invocation with its borrowed bindings and RTL signals.
pub(super) struct ChildInstance<'a> {
    pub child_name: &'a str,
    pub sig: &'a InstanceSignals,
    pub ports: Option<&'a ModulePorts<'a>>,
    pub args: &'a BTreeMap<String, Arg>,
}

/// Only a stream forwarded through an upper task can expose separate
/// peek ports. A FIFO and a kernel input present one front element.
#[derive(Clone, Copy)]
pub(super) enum StreamSource<'a> {
    Fifo,
    Kernel(&'a ModulePorts<'a>),
    Forwarded(&'a ModulePorts<'a>),
}

impl ChildInstance<'_> {
    pub(super) fn build<'p>(
        &self,
        parent: &mut MutableModule,
        mmaps: &ChildMmaps<'_>,
        source: impl Fn(&str) -> StreamSource<'p>,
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
                let pin = self.ports.and_then(|p| p.pins.scalar(port)).unwrap_or(port);
                ports.push(PortArg::new(pin, self.sig.expr(port)));
            } else if let Some(wire) = arg.name() {
                if arg.cat.is_mmap_like() {
                    for binding in &mmaps[port.as_str()] {
                        binding.connect(parent, &mut ports, self, arg.cat, &bridge_reset)?;
                    }
                } else {
                    // Upper streams may forward frame views.
                    add_stream_portargs(
                        &mut ports,
                        port,
                        wire,
                        arg.cat,
                        source(wire),
                        self.ports,
                        arg.cat.is_frames() || view_frame(port),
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
    source: StreamSource<'_>,
    child_rtl: Option<&ModulePorts<'_>>,
    frames: bool,
) {
    let base = sanitize_array_name(parent);
    let output = cat.is_output_stream();
    if frames {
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
                stream_signal(Some(module), parent, suffix)
            }
        };
        port_args.push(PortArg::signal(
            stream_signal(child_rtl, child, suffix),
            &signal,
        ));
        if !output && pin.direction == PortDir::Input {
            if let Some(port) = peek_port(suffix) {
                let peek = match source {
                    StreamSource::Forwarded(module) => {
                        module.stream(parent, suffix, true).map(|p| p.name.clone())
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
        parent: &mut MutableModule,
        port_args: &mut Vec<PortArg>,
        child: &ChildInstance<'_>,
        category: ArgCategory,
        reset: &Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let child_port = &self.interface;
        let offset_sig = child.sig.offset(child_port);
        let signal = |port: &AxiPort| {
            PortArg::new(
                format!("m_axi_{child_port}{}", port.suffix),
                m_axi::slave_signal(&self.prefix, port, self.shared_ids),
            )
        };
        match MmapPins::resolve(child.ports, child_port, category) {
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
                    self.add_bridge(parent, &bridge, reset)?;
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
