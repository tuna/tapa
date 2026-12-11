//! Child `ModuleInstance` assembly: handshake, scalar, stream, and mmap
//! port-arg wiring for one child task instance.

use std::collections::BTreeMap;

use tapa_ir::port::ArgCategory;
use tapa_ir::{Arg, AxiEndpoint, Task};
use tapa_protocol::{
    frame_signals, stream_peek_port_name, stream_port_name, HANDSHAKE_CLK, HANDSHAKE_RST_N,
    ISTREAM_SUFFIXES, M_AXI_PREFIX, OSTREAM_SUFFIXES,
};
use tapa_rtl::builder::{Expr, ModuleInstance, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::VerilogModule;

use crate::instance_signals::InstanceSignals;
use crate::passes::frames::frame_wire;
use crate::passes::{
    async_mmap, child_memory_interface, child_offset_wire, m_axi, TaskStageInputs,
};

/// Per-instance routing for child mmap arguments, by child port and channel
/// of an upper child's hmap port (`rtl_state::child_memory_channels`), each
/// with the parent argument it binds; absent entries are direct.
#[derive(Debug, Default)]
pub struct ChildMmapBindings<'a> {
    bindings: BTreeMap<(&'a str, Option<u32>), (&'a str, ChildMmapBinding)>,
}

/// How one child mmap argument reaches the parent AXI wires.
/// Only crossbar routes adapt IDs; pipeline routes apply only to direct mmaps.
#[derive(Debug)]
pub enum ChildMmapBinding {
    Direct,
    Crossbar {
        slave_index: usize,
        wire_id_width: u32,
        child_id_width: u32,
    },
    Pipelined {
        wire_prefix: String,
    },
}

impl<'a> ChildMmapBindings<'a> {
    /// Invert the validated parent connections once, preserving each
    /// crossbar's slave order and the child port's hmap channel indices.
    pub(super) fn by_instance(
        parent: &Task,
        inputs: &'a TaskStageInputs,
    ) -> BTreeMap<(&'a str, usize), Self> {
        let mut bindings = BTreeMap::new();
        for conn in inputs.mmap_conns.values() {
            let crossbar = m_axi::needs_crossbar(conn);
            let wire_id_width = m_axi::crossbar_slave_id_width(conn);
            for (slave_index, slave) in conn.slaves.iter().enumerate() {
                let idx = usize::try_from(slave.inst_idx).expect("index came from enumerate");
                let binding = if crossbar {
                    ChildMmapBinding::Crossbar {
                        slave_index,
                        wire_id_width,
                        child_id_width: slave.id_width,
                    }
                } else {
                    // Only direct connections can have routed pipelines.
                    let prefix = inputs.axi_pipeline_plan.as_ref().and_then(|plan| {
                        let instance = &parent.tasks[&slave.task][idx];
                        plan.child_wire_prefix(&AxiEndpoint {
                            instance: instance.canonical_name(&slave.task, idx).into_owned(),
                            port: slave.port.clone(),
                            top_port: conn.arg_name.clone(),
                        })
                    });
                    prefix.map_or(ChildMmapBinding::Direct, |wire_prefix| {
                        ChildMmapBinding::Pipelined { wire_prefix }
                    })
                };
                let child = bindings
                    .entry((slave.task.as_str(), idx))
                    .or_insert_with(Self::default);
                child
                    .bindings
                    .insert((&slave.port, slave.channel), (&conn.arg_name, binding));
            }
        }
        bindings
    }

    pub fn get<'b>(&'b self, port: &'b str, channel: Option<u32>) -> &'b ChildMmapBinding {
        self.bindings
            .get(&(port, channel))
            .map_or(&ChildMmapBinding::Direct, |(_, binding)| binding)
    }

    /// The channels the child port reaches memory through, in channel order.
    fn channels<'b>(
        &'b self,
        port: &'b str,
    ) -> impl Iterator<Item = (Option<u32>, &'b ChildMmapBinding)> {
        let mut channels = self
            .bindings
            .range((port, None)..=(port, Some(u32::MAX)))
            .map(|(&(_, channel), (_, binding))| (channel, binding))
            .peekable();
        let direct = channels
            .peek()
            .is_none()
            .then_some((None, &ChildMmapBinding::Direct));
        direct.into_iter().chain(channels)
    }

    /// Every binding, with the parent argument it routes.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ChildMmapBinding)> {
        self.bindings.values().map(|(arg, binding)| (*arg, binding))
    }
}

impl ChildMmapBinding {
    pub fn upstream_wire_prefix(&self, arg_name: &str) -> String {
        let slave_index = match self {
            Self::Crossbar { slave_index, .. } => Some(*slave_index),
            Self::Direct | Self::Pipelined { .. } => None,
        };
        mmap_wire_prefix(arg_name, slave_index)
    }

    pub fn wire_prefix(&self, arg_name: &str) -> String {
        match self {
            Self::Pipelined { wire_prefix } => wire_prefix.clone(),
            Self::Direct | Self::Crossbar { .. } => self.upstream_wire_prefix(arg_name),
        }
    }

    /// The ID widths of a crossbar route: its slave wires', and the
    /// child's own.
    pub(super) fn id_widths(&self) -> Option<(u32, u32)> {
        match self {
            Self::Crossbar {
                wire_id_width,
                child_id_width,
                ..
            } => Some((*wire_id_width, *child_id_width)),
            Self::Direct | Self::Pipelined { .. } => None,
        }
    }
}

/// One invocation with its borrowed bindings, logical name and RTL signals.
pub(super) struct ChildInstance<'a> {
    pub child_name: &'a str,
    pub logical_inst_name: &'a str,
    pub sig: &'a InstanceSignals,
    pub args: &'a BTreeMap<String, Arg>,
}

impl ChildInstance<'_> {
    pub(super) fn build(
        &self,
        mmap_bindings: &ChildMmapBindings<'_>,
        is_fifo: impl Fn(&str) -> bool,
        view_frame: impl Fn(&str) -> Option<u32>,
        parent_rtl: Option<&VerilogModule>,
        child_rtl: Option<&VerilogModule>,
        reset_n: Expr,
    ) -> ModuleInstance {
        let instance_name = self.sig.instance_name();
        let mut port_args = Vec::new();

        // Clock and reset
        port_args.push(PortArg::new(HANDSHAKE_CLK, Expr::ident(HANDSHAKE_CLK)));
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
            if cat.is_scalar() {
                // Scalar: connect to per-instance pipeline signal, whichever
                // parent wire or constant feeds it.
                let pipeline_name = format!("{instance_name}__{child_port}");
                port_args.push(PortArg::new(
                    child_port.as_str(),
                    Expr::ident(pipeline_name),
                ));
                continue;
            }
            // Every other category binds a named parent wire; a constant there
            // has nothing to connect to.
            let Some(parent) = arg.name() else { continue };
            match cat {
                ArgCategory::Scalar => unreachable!("handled above"),
                ArgCategory::Istream
                | ArgCategory::Istreams
                | ArgCategory::Ostream
                | ArgCategory::Ostreams
                | ArgCategory::Iframes
                | ArgCategory::Oframes => add_stream_portargs(
                    &mut port_args,
                    child_port,
                    parent,
                    cat,
                    is_fifo(parent),
                    parent_rtl,
                    child_rtl,
                ),
                ArgCategory::Mmap => {
                    // Each M-AXI interface the port reaches memory through
                    // connects to its per-instance pipeline offset, and to the
                    // crossbar's downstream wires when it has a slave index,
                    // else straight to the parent's M-AXI signals.
                    for (channel, binding) in mmap_bindings.channels(child_port) {
                        add_direct_mmap_portargs(
                            &mut port_args,
                            &child_memory_interface(child_port, channel),
                            &child_offset_wire(instance_name, child_port, channel),
                            &binding.wire_prefix(parent),
                            binding.id_widths(),
                            None,
                            child_rtl,
                        );
                    }
                }
                ArgCategory::AsyncMmap => {
                    // Connect to per-instance pipeline offset
                    let offset_sig = child_offset_wire(instance_name, child_port, None);
                    // Bind M-AXI channel ports:
                    // If crossbar exists (slave index present), bind to downstream wires
                    // Otherwise bind directly to upstream parent m_axi signals
                    let binding = mmap_bindings.get(child_port, None);
                    let m_axi_wire_prefix = binding.wire_prefix(parent);
                    match child_rtl {
                        Some(module) if async_mmap::has_direct_m_axi_ports(module, child_port) => {
                            // Without its own offset port, the child binds
                            // only the ports it declares.
                            let has_offset = module
                                .find_port(&direct_mmap_offset_port(child_rtl, child_port))
                                .is_some();
                            add_direct_mmap_portargs(
                                &mut port_args,
                                child_port,
                                &offset_sig,
                                &m_axi_wire_prefix,
                                binding.id_widths(),
                                (!has_offset).then_some(module),
                                child_rtl,
                            );
                        }
                        Some(module) => {
                            let bridge_base =
                                async_mmap::bridge_base_from_m_axi_prefix(&m_axi_wire_prefix);
                            port_args.extend(async_mmap::child_portargs(
                                module,
                                child_port,
                                &bridge_base,
                                &offset_sig,
                            ));
                        }
                        None => {}
                    }
                }
            }
        }

        ModuleInstance::new(self.child_name, instance_name).with_ports(port_args)
    }
}

/// A local FIFO uses its data wires for both reads and peeks. Passthrough
/// ports follow each module's HLS spellings, including scalar/array peeks.
fn add_stream_portargs(
    port_args: &mut Vec<PortArg>,
    child: &str,
    parent: &str,
    cat: ArgCategory,
    local: bool,
    parent_rtl: Option<&VerilogModule>,
    child_rtl: Option<&VerilogModule>,
) {
    let base = sanitize_array_name(parent);
    let output = cat.is_output_stream();
    if cat.is_frames() {
        // A local frame view binds to a channel of banks. A passthrough
        // forwards the view's wires from a channel higher up the graph.
        let child = sanitize_array_name(child);
        for &(suffix, _, _) in frame_signals(output) {
            let signal = if local {
                frame_wire(parent, cat, suffix)
            } else {
                format!("{base}{suffix}")
            };
            port_args.push(PortArg::new(
                format!("{child}{suffix}"),
                Expr::ident(signal),
            ));
        }
        return;
    }

    let signal = |suffix: &str, peek: bool| {
        if local {
            return format!("{base}{suffix}");
        }
        if peek {
            return parent_rtl
                .and_then(|module| resolve_peek_port_name(module, parent, suffix))
                .unwrap_or_else(|| stream_peek_port_name(&base, suffix));
        }
        resolve_stream_port(parent_rtl, parent, suffix)
    };
    let peek_port = |suffix: &str| resolve_peek_port_name(child_rtl?, child, suffix);
    let suffixes = if output {
        OSTREAM_SUFFIXES
    } else {
        ISTREAM_SUFFIXES
    };
    for &suffix in suffixes {
        port_args.push(PortArg::new(
            resolve_stream_port(child_rtl, child, suffix),
            Expr::ident(signal(suffix, false)),
        ));
        if !output && matches!(suffix, "_dout" | "_empty_n") {
            if let Some(port) = peek_port(suffix) {
                port_args.push(PortArg::new(port, Expr::ident(signal(suffix, true))));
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
fn resolve_stream_port(module: Option<&VerilogModule>, name: &str, suffix: &str) -> String {
    module
        .and_then(|module| module.get_port_of(name, suffix))
        .map_or_else(
            || stream_port_name(&sanitize_array_name(name), suffix),
            |p| p.name.clone(),
        )
}

/// Direct-offset scalar port name on the child HLS module. Vitis HLS
/// through 2024.2 emits `<port>_offset` for `offset=direct` `m_axi`
/// interfaces; 2025.1+ renamed the generated scalar to `<port>_r`.
/// Prefer the conventional spelling and fall back to the 2025 one only
/// when the parsed child RTL ships it exclusively, so pin names always
/// match the module actually packaged.
fn direct_mmap_offset_port(child_rtl: Option<&VerilogModule>, child_port: &str) -> String {
    let conventional = format!("{child_port}_offset");
    if let Some(module) = child_rtl {
        if module.find_port(&conventional).is_none() {
            let vitis_2025 = format!("{child_port}_r");
            if module.find_port(&vitis_2025).is_some() {
                return vitis_2025;
            }
        }
    }
    conventional
}

fn add_direct_mmap_portargs(
    port_args: &mut Vec<PortArg>,
    child_port: &str,
    offset_sig: &str,
    m_axi_wire_prefix: &str,
    id_widths: Option<(u32, u32)>,
    child_rtl_filter: Option<&VerilogModule>,
    child_rtl: Option<&VerilogModule>,
) {
    let offset_port = direct_mmap_offset_port(child_rtl, child_port);
    if child_rtl_filter.is_none_or(|module| module.find_port(&offset_port).is_some()) {
        port_args.push(PortArg::new(offset_port, Expr::ident(offset_sig)));
    }
    for suffix in tapa_protocol::m_axi_compact_suffixes() {
        let child_axi_port = format!("m_axi_{child_port}{suffix}");
        if child_rtl_filter.is_none_or(|module| module.find_port(&child_axi_port).is_some()) {
            let wire_name = format!("{m_axi_wire_prefix}{suffix}");
            port_args.push(PortArg::new(
                child_axi_port.as_str(),
                direct_mmap_connection_expr(&wire_name, suffix, id_widths),
            ));
        }
    }
}

fn direct_mmap_connection_expr(
    wire_name: &str,
    suffix: &str,
    id_widths: Option<(u32, u32)>,
) -> Expr {
    let is_id = matches!(suffix, "_ARID" | "_AWID" | "_BID" | "_RID");
    let Some((target_width, child_width)) = id_widths else {
        return Expr::ident(wire_name);
    };
    if !is_id || target_width <= 1 || child_width >= target_width {
        return Expr::ident(wire_name);
    }
    Expr::range(
        Expr::ident(wire_name),
        Expr::int(u64::from(child_width - 1)),
        Expr::int(0),
    )
}

fn mmap_wire_prefix(arg_name: &str, slave_index: Option<usize>) -> String {
    let sanitized_arg = sanitize_array_name(arg_name);
    match slave_index {
        Some(slave_idx) => crate::m_axi::crossbar_slave_prefix(&sanitized_arg, slave_idx),
        None => format!("{M_AXI_PREFIX}{sanitized_arg}"),
    }
}

fn array_name_parts(name: &str) -> Option<(&str, &str, &str)> {
    let left = name.find('[')?;
    let right = name[left + 1..].find(']')? + left + 1;
    Some((&name[..left], &name[left + 1..right], &name[right + 1..]))
}

/// Resolve the peek port belonging to stream `name` on `module`. Array
/// elements (`in_q[0]`) map to `{base}_peek_{idx}{tail}{suffix}`; scalar
/// streams go through the usual `{name}{infix}_peek{suffix}` infix search.
/// Vitis HLS spells the one channel of a one-channel array (`in[0]` of an
/// `istreams<T, 1>`) like a scalar stream, `in_peek_dout`, as
/// `VerilogModule::get_port_of` finds its other ports.
fn resolve_peek_port_name(module: &VerilogModule, name: &str, suffix: &str) -> Option<String> {
    let scalar = |name: &str| {
        module
            .get_port_of(name, &format!("_peek{suffix}"))
            .map(|p| p.name.clone())
    };
    if let Some((base, idx, tail)) = array_name_parts(name) {
        let candidate = format!("{base}_peek_{idx}{tail}{suffix}");
        return module
            .find_port(&candidate)
            .map(|p| p.name.clone())
            .or_else(|| {
                (idx == "0" && tail.is_empty())
                    .then(|| scalar(base))
                    .flatten()
            });
    }
    scalar(name)
}

#[cfg(test)]
mod tests;
