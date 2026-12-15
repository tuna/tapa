//! Child `ModuleInstance` assembly: handshake, scalar, stream, and mmap
//! port-arg wiring for one child task instance.

use std::collections::{BTreeMap, HashMap};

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
use crate::passes::{async_mmap, child_memory_interface, m_axi, passthrough, AxiPipeline};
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

/// Index one lazy sequence per argument, independent of the hmap's channel count.
pub(super) fn child_mmaps<'a>(
    connections: &'a BTreeMap<String, MMapConnection>,
    plan: &'a [AxiPipeline<'_>],
) -> HashMap<(&'a str, &'a str), impl Iterator<Item = ChildMmap<'a>> + Clone> {
    let pipelines: HashMap<_, _> = plan.iter().map(AxiPipeline::child_wire).collect();
    let count = connections.values().map(|c| c.slave_ports().len()).sum();
    let mut children = HashMap::with_capacity(count);
    for (parent, conn) in connections {
        let direct = pipelines.get(parent.as_str()).copied();
        let mut first = 0;
        for slave in conn.slave_ports() {
            let shared_ids = conn
                .needs_crossbar()
                .then_some((conn.slave_id_width(), slave.id_width));
            let channels = crate::rtl_state::child_memory_channels(slave.channels);
            let lanes = (first..)
                .zip(channels)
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
                });
            children.insert((slave.instance.as_str(), slave.port.as_str()), lanes);
            first += slave.channels.unwrap_or(1) as usize;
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
        for (wire, bits) in bridge.signals(base) {
            module.require_wire(wire, bits)?;
        }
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
pub(super) enum StreamSource<'a> {
    Fifo(String),
    Kernel(&'a ModulePorts<'a>),
    Forwarded(&'a ModulePorts<'a>),
}

impl ChildInstance<'_> {
    pub(super) fn build<'p, 'm, I: IntoIterator<Item = ChildMmap<'m>>>(
        &self,
        parent: &mut MutableModule,
        mmaps: impl Fn(&str) -> I,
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
                ports.push(PortArg::signal(pin, self.sig.scalar_name(port)));
            } else if let Some(wire) = arg.name() {
                if arg.cat.is_mmap_like() {
                    for binding in mmaps(port) {
                        binding.connect(parent, &mut ports, self, arg.cat, &bridge_reset)?;
                    }
                } else {
                    // Upper streams may forward frame views.
                    add_stream_portargs(
                        &mut ports,
                        port,
                        wire,
                        arg.cat,
                        &source(wire),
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
    source: &StreamSource<'_>,
    child_rtl: Option<&ModulePorts<'_>>,
    frames: bool,
) {
    let output = cat.is_output_stream();
    if frames {
        // A local frame view binds to a channel of banks. A passthrough
        // forwards the view's wires from a channel higher up the graph.
        let child = sanitize_array_name(child);
        let base = sanitize_array_name(parent);
        for &(suffix, _, _) in frame_signals(output) {
            let signal = if matches!(source, StreamSource::Fifo(_)) {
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
            if let Some(port) = peek_port(suffix) {
                let peek = match source {
                    StreamSource::Forwarded(module) => {
                        module.stream(parent, suffix, true).map(|p| p.name.clone())
                    }
                    StreamSource::Fifo(_) | StreamSource::Kernel(_) => None,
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
        let offset_sig = child.sig.offset(&self.interface);
        let child_port = child
            .ports
            .map_or(self.interface.as_str(), |p| p.pins.memory(&self.interface));
        let signal = |port: &AxiPort| {
            PortArg::new(
                format!("m_axi_{child_port}{}", port.suffix),
                m_axi::slave_signal(&self.prefix, port, self.shared_ids),
            )
        };
        match MmapPins::resolve(child.ports, &self.interface, category) {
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
