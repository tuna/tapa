//! M-AXI memory-mapped connection aggregation.
//!
//! [`MMapConnection`]/[`MMapSlave`] are the crossbar-facing view of a shared
//! mmap argument: child ports bound to one argument become one slave each,
//! with channel geometry validated and nested aggregation rolled up into
//! parent-facing ID widths. The [`direct`] submodule catalogs child M-AXI
//! interfaces wired straight to a top-level mmap port.

pub mod direct;

use std::collections::{btree_map::Entry, BTreeMap};

use tapa_ir::task::{Invocation, TaskLevel};
use tapa_ir::{MemoryGeometry, Port as IrPort, PortBinding};
use tapa_protocol::{AxiWidth, AXI_ADDR_WIDTH};

use super::ModulePorts;
use crate::error::CodegenError;
use crate::passes::async_mmap::mmap_offset;
use crate::state::rtl_state::routing_id_bits;

/// The memory the parent hands the child, in the host element layout.
fn merge_mmap_port_metadata(
    parent_task_name: &str,
    parent_port_name: &str,
    binding: &PortBinding<'_>,
) -> Result<MemoryGeometry, CodegenError> {
    let (parent, child) = (binding.parent_port, binding.port);
    let (child_task_name, child_port_name) = (binding.invocation.0, binding.port_name);
    let dimension = |field: &str, unit: &str, get: fn(&IrPort) -> Option<u32>| match (
        parent.and_then(get),
        child.and_then(get),
    ) {
        (Some(p), Some(c)) if p != c => Err(CodegenError::InvalidMmapConnection(format!(
            "mmap {field} mismatch: `{parent_task_name}.{parent_port_name}` declares {p}{unit}, \
                 but `{child_task_name}.{child_port_name}` declares {c}{unit}"
        ))),
        (p, c) => Ok(p.or(c)),
    };
    let element_width = dimension("width", " bits", |p| Some(p.width))?.ok_or_else(|| {
        CodegenError::InvalidMmapConnection(format!(
            "neither `{parent_task_name}.{parent_port_name}` nor `{child_task_name}.{child_port_name}` \
             declares the mmap element width"
        ))
    })?;
    binding
        .argument
        .cat
        .check_async_mmap_width(child_task_name, child_port_name, element_width)
        .map_err(CodegenError::InvalidMmapConnection)?;
    MMapConnection::axi_geometry(
        format_args!("mmap argument `{parent_task_name}.{parent_port_name}`"),
        element_width,
        dimension("channel-count", "", |p| p.chan_count)?,
        dimension("channel-size", "", |p| p.chan_size)?,
    )
}

fn lane_count(channels: Option<u32>) -> u32 {
    channels.unwrap_or(1)
}

/// The M-AXI interfaces through which a child port reaches the
/// memory bound to it: the port itself (`None`), or each channel of an
/// upper task's hmap port, which carries that channel of the parent's hmap.
pub fn child_memory_channels(count: Option<u32>) -> impl Iterator<Item = Option<u32>> + Clone {
    (0..lane_count(count)).map(move |i| count.map(|_| i))
}

/// A child port bound to an mmap argument. An upper child's hmap
/// presents one crossbar slave per channel.
#[derive(Debug, Clone, Copy)]
pub struct MMapSlave<'g> {
    pub binding: PortBinding<'g>,
    /// First physical lane assigned in the parent's argument order.
    pub first: u32,
    /// The 32-bit `S*_THREADS` parameter for this port. A leaf presents
    /// one thread, an upper child presents the aggregate of its slaves.
    pub threads: u32,
    /// Read and write ID widths presented by this child.
    pub id_widths: [u32; 2],
    /// Declared physical pins in compact protocol order.
    pub(crate) declared: u64,
}

impl MMapSlave<'_> {
    /// A plain mmap uses one unindexed interface spanning the whole memory.
    pub fn channels(&self) -> Option<u32> {
        self.binding.port.and_then(|port| port.chan_count)
    }
}

/// Direct routing uses logical names. Only emission selects physical bus aliases.
pub type Connections<'g> = BTreeMap<&'g str, MMapConnection<'g>>;

/// Aggregated M-AXI memory-mapped connection info for a single argument.
#[derive(Debug, Clone)]
pub struct MMapConnection<'g> {
    /// Host element width and optional hmap channel shape.
    pub geometry: MemoryGeometry,
    /// Physical M-AXI data width. HLS may move several elements per beat.
    pub bus_width: u32,
    ports: Vec<MMapSlave<'g>>,
    /// Physical lanes, including each channel of an upper child's hmap.
    pub slave_count: u32,
    /// Width shared by all slave wires.
    pub slave_id_width: u32,
    /// Parent-facing ID width, including routing bits.
    pub id_width: u32,
    /// Sum of the per-slave thread parameters across all lanes.
    pub total_threads: u64,
}

impl<'g> MMapConnection<'g> {
    /// Physical crossbar regions and logical hmap offsets share the same bus.
    /// The channel selector followed by its byte offset must fit without aliasing.
    pub(crate) fn axi_geometry(
        label: impl std::fmt::Display,
        element_width: u32,
        count: Option<u32>,
        size: Option<u32>,
    ) -> Result<MemoryGeometry, CodegenError> {
        let geometry = MemoryGeometry::new(element_width, count, size)
            .map_err(|err| CodegenError::InvalidMmapConnection(format!("{label}: {err}")))?;
        if let Some(width) = geometry.channel_addr_width() {
            let bits = width + routing_id_bits(geometry.channel_count());
            if bits > AXI_ADDR_WIDTH {
                return Err(CodegenError::InvalidMmapConnection(format!(
                    "{label}: hmap channels need {bits} address bits on a {AXI_ADDR_WIDTH}-bit M-AXI bus"
                )));
            }
        }
        Ok(geometry)
    }

    pub(crate) fn master<'a>(
        &self,
        slave: &MMapSlave<'_>,
        channel: Option<u32>,
        child: Option<&'a ModulePorts<'_>>,
        port: &'a str,
        (source, control): (Option<&ModulePorts<'_>>, bool),
    ) -> Result<(&'a str, Option<String>), tapa_rtl::BuilderError> {
        let cat = slave.binding.argument.cat;
        let (bus, address) = mmap_offset(child, port, cat, slave.declared != 0);
        let required = || {
            if let Some(bits) = self.geometry.channel_addr_width() {
                // A plain view starts at zero, each channel at its byte offset.
                return channel.filter(|&i| i != 0).map(|i| bits + i.bit_width());
            }
            if control {
                return Some(AXI_ADDR_WIDTH);
            }
            let source = source?;
            let base = source.controls.memory(slave.binding.argument.name()?);
            let (pin, bits) = source.scalar(&source.controls.offset(&base))?;
            (pin.direction == tapa_rtl::port::Direction::Input).then_some(bits?.min(AXI_ADDR_WIDTH))
        };
        if let Some((module, name)) = child.zip(address.as_deref()) {
            if let Some((pin, bits)) = module.pin_with_width(name) {
                let width = bits
                    .filter(|&n| n < AXI_ADDR_WIDTH)
                    .and_then(|_| required());
                module.check_pin(pin, tapa_protocol::PortDir::Input, width, true)?;
            }
        }
        Ok((bus, address))
    }

    /// Sharing and all hmaps (including single-channel ones) need a crossbar.
    pub(crate) fn needs_crossbar(&self) -> bool {
        self.slave_count > 1 || self.geometry.is_hmap()
    }

    /// Grouping `Task::arguments` by parent keeps the task, invocation
    /// and port order within each bus, independently of emission order.
    pub(crate) fn slave(&self, call: Invocation<'_>, port: &str) -> &MMapSlave<'g> {
        let index = self
            .ports
            .binary_search_by_key(&(call.0, call.1, port), |slave| {
                let (child, index, _) = slave.binding.invocation;
                (child, index, slave.binding.port_name)
            })
            .expect("every memory argument has a planned slave");
        &self.ports[index]
    }

    /// Expand hmap channels only when emitting wires, in child port order.
    pub fn slaves(&self) -> impl Iterator<Item = (&MMapSlave<'g>, Option<u32>)> {
        self.ports.iter().flat_map(|slave| {
            child_memory_channels(slave.channels()).map(move |channel| (slave, channel))
        })
    }

    /// One bit per master/slave pair in each `M_CONNECT` mask.
    pub(crate) fn connect_bits(&self) -> u64 {
        u64::from(self.slave_count) * u64::from(self.geometry.channel_count())
    }

    /// `axi_crossbar_{rd,wr}.v` slices 32 bits per slave. Larger counts
    /// have the same effect as the largest encodable one because
    /// `axi_crossbar_addr.v` limits active threads to `S_ACCEPT`.
    fn parent_threads(&self) -> u32 {
        u32::try_from(self.total_threads).unwrap_or(u32::MAX)
    }
}

type MmapPlans<'g> = BTreeMap<&'g str, Connections<'g>>;
/// Parent-facing ID widths, outstanding threads, physical data width and declared pins.
type MmapSummary = ([u32; 2], u32, Option<u32>, u64);

impl<'g> crate::state::Interfaces<'g> {
    /// Child memory arguments keyed by their logical parent argument.
    /// Resolve each physical bus base with `task.control_names(target).memory(key)`.
    pub fn connections(&self, task_name: &str) -> Result<Connections<'g>, CodegenError> {
        let root = self
            .graph
            .tasks
            .get_key_value(task_name)
            .map(|(name, _)| name.as_str());
        self.plan_mmaps(root)?
            .0
            .remove(task_name)
            .ok_or_else(|| CodegenError::TaskNotFound(task_name.to_owned()))
    }

    /// Aggregate each task once from the original HLS interfaces, before
    /// generation replaces any of the upper modules.
    pub(crate) fn plan_mmaps(
        &self,
        roots: impl IntoIterator<Item = &'g str>,
    ) -> Result<(MmapPlans<'g>, tapa_ir::graph::ForwardedPorts<'g, '_>), CodegenError> {
        // A child's physical port and nested fanout are the same for
        // every instance, even when several different parents invoke it.
        let mut summaries = BTreeMap::new();
        self.graph
            .try_summarize_hierarchy(roots, Some(&self.declarations), |name, task, done| {
                self.task_mmaps(name, task, done, &mut summaries)
            })
    }

    fn task_mmaps(
        &self,
        task_name: &str,
        task: &'g tapa_ir::Task,
        done: &MmapPlans<'_>,
        summaries: &mut BTreeMap<(&'g str, &'g str), MmapSummary>,
    ) -> Result<Connections<'g>, CodegenError> {
        let mut groups = Connections::new();
        let mut overflow = None;

        for raw @ (invocation, child_port_name, arg) in task.arguments() {
            let Some(parent_arg_name) = arg.name().filter(|_| arg.cat.is_mmap_like()) else {
                continue;
            };
            let binding = self.declarations.binding(task_name, raw);
            let child_task_name = invocation.0;
            let key = (child_task_name, child_port_name);
            let (id_widths, child_threads, child_bus_width, declared) = match summaries.entry(key) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => *entry.insert(self.child_mmap_summary(key, done)?),
            };

            let geometry = merge_mmap_port_metadata(task_name, parent_arg_name, &binding)?;
            let bus_width = child_bus_width.unwrap_or_else(|| geometry.data_width());
            let conn = groups
                .entry(parent_arg_name)
                .or_insert_with(|| MMapConnection {
                    geometry,
                    bus_width,
                    ports: Vec::with_capacity(1),
                    slave_count: 0,
                    slave_id_width: 1,
                    id_width: 1,
                    total_threads: 0,
                });
            if conn.bus_width != bus_width || conn.geometry != geometry {
                let (existing, width) = (conn.geometry, conn.bus_width);
                return Err(CodegenError::InvalidMmapConnection(format!(
                    "mmap argument `{task_name}.{parent_arg_name}` has conflicting data \
                     widths or channel shapes at `{child_task_name}.{child_port_name}`: \
                     {existing:?} on {width} bits vs {geometry:?} on {bus_width} bits"
                )));
            }
            let slave = MMapSlave {
                binding,
                first: conn.slave_count,
                threads: child_threads,
                id_widths,
                declared,
            };
            let count = lane_count(slave.channels());
            let Some(end) = slave.first.checked_add(count) else {
                // Report the first overflowing bus by name after checking all bindings.
                overflow = Some(parent_arg_name.min(overflow.unwrap_or(parent_arg_name)));
                continue;
            };
            conn.slave_count = end;
            conn.slave_id_width = id_widths.into_iter().fold(conn.slave_id_width, u32::max);
            // At most u32::MAX lanes, each with a u32 thread count.
            conn.total_threads += u64::from(count) * u64::from(child_threads);
            conn.ports.push(slave);
        }
        for (&name, conn) in &mut groups {
            let invalid = |reason: &str| {
                CodegenError::InvalidMmapConnection(format!("{reason} for argument `{name}`"))
            };
            if overflow == Some(name) {
                return Err(invalid("M-AXI slave count exceeds u32"));
            }
            conn.id_width = id_width_for_slaves(conn.slave_id_width, conn.slave_count)
                .ok_or_else(|| invalid("M-AXI ID width including routing bits exceeds u32"))?;
        }
        Ok(groups)
    }

    /// An upper child presents its nested aggregate. A leaf presents one
    /// thread and the bus width HLS chose (e.g. 128 bits for a 96-bit
    /// record). Without an M-AXI pin, an async bridge uses whole elements.
    fn child_mmap_summary(
        &self,
        (child, port): (&str, &str),
        done: &MmapPlans<'_>,
    ) -> Result<MmapSummary, CodegenError> {
        let upper = self
            .graph
            .tasks
            .get(child)
            .filter(|task| task.level == TaskLevel::Upper)
            .and_then(|_| done.get(child));
        let (nested_id_width, threads, bus_width) = upper
            .and_then(|connections| connections.get(port))
            .map_or((1, 1, None), |conn| {
                (conn.id_width, conn.parent_threads(), Some(conn.bus_width))
            });
        let Some(pins) = self.get(child) else {
            return Ok(([nested_id_width; 2], threads, bus_width, 0));
        };
        let interface = pins.controls.memory(port);
        let master = pins.pins.memory(&interface);
        let invalid =
            |detail| CodegenError::InvalidMmapConnection(format!("child `{child}`: {detail}"));
        let mut widths = tapa_protocol::AxiWidths::default();
        let mut probe = crate::m_axi::master_pin(master, "");
        let len = probe.len();
        let mut declared = 0;
        for (bit, entry) in crate::m_axi::compact_pins() {
            probe.truncate(len);
            probe.push_str(entry.suffix);
            let Some((pin, bits)) = pins.bus_pin(&probe) else {
                continue;
            };
            declared |= bit;
            let name = &pin.name;
            // A generated upper interface supplies its own widths below.
            pin.check_axi(entry, bits.filter(|_| upper.is_none()))
                .map_err(invalid)?;
            let rule = entry.width_rule();
            if matches!(rule, AxiWidth::Id { .. }) {
                if bits.is_none() {
                    return Err(invalid(format!(
                        "cannot resolve ID width of child RTL port `{child}.{name}`"
                    )));
                }
            } else if upper.is_some() {
                continue;
            }
            widths.observe(name, rule, bits).map_err(invalid)?;
        }
        let id_widths = widths
            .ids
            .map(|bits| nested_id_width.max(bits.unwrap_or(1)));
        let width = widths.data_width().map_err(invalid)?;
        // An idle upper port still presents its generated master to the caller.
        let width = bus_width.or(width).or_else(|| {
            upper.filter(|_| declared == 0)?;
            Some(tapa_ir::port::platform_axi_width(
                pins.declaration(port)?.width,
            ))
        });
        Ok((id_widths, threads, width, declared))
    }
}

/// Compute the parent-facing AXI ID width: the child's own ID width
/// (`child_id_width`, at least 1) plus the routing bits needed to
/// distinguish the `n` crossbar slaves.
fn id_width_for_slaves(child_id_width: u32, n: u32) -> Option<u32> {
    child_id_width.checked_add(routing_id_bits(n))
}

/// Check both the memory error variant and the offending connection.
#[cfg(test)]
#[track_caller]
fn check_mmap_error(result: Result<impl std::fmt::Debug, CodegenError>, expected: &[&str]) {
    let Err(CodegenError::InvalidMmapConnection(error)) = result else {
        panic!("expected an invalid mmap connection, got {result:?}");
    };
    for text in expected {
        assert!(error.contains(text), "expected '{text}', got {error}");
    }
}

#[cfg(test)]
mod tests {
    use crate::fixture::{
        channelized, design, hmap_port, mmap_arg, mmap_port, nested_shared_mmap, task,
        typed_mmap_port,
    };
    use crate::state::rtl_state::TopologyWithRtl;
    use serde_json::{json, Value};
    use tapa_ir::Design;
    use tapa_rtl::VerilogModule;

    use super::*;

    /// The shared reject-fixture design: `top` owns `parent_ports` and
    /// forwards its `elems` mmap argument to one leaf child per
    /// `(name, port)` entry, each bound under its own port name.
    fn mmap_design(parent_ports: &[Value], children: &[(&str, Value)]) -> Design {
        let top = task("top", "upper", |t| {
            t["ports"] = json!(parent_ports);
            for (name, port) in children {
                t["tasks"][*name] = json!([{
                    "args": {port["name"].as_str().unwrap(): mmap_arg("elems")}
                }]);
            }
        });
        let leaves = children
            .iter()
            .map(|(name, port)| task(name, "lower", |t| t["ports"] = json!([port])));
        design("top", "xilinx-hls", std::iter::once(top).chain(leaves))
    }

    #[test]
    fn id_width_calculation() {
        for (count, width) in [(0, 1), (1, 1), (2, 2), (3, 3), (4, 3), (7, 4), (8, 4)] {
            assert_eq!(id_width_for_slaves(1, count), Some(width));
        }
    }

    #[test]
    fn channelized_children_count_all_slaves_without_expanding_the_graph() {
        let port = hmap_port("elems", u32::MAX);
        let plan = |children: &[(&str, Value)]| {
            TopologyWithRtl::from(mmap_design(std::slice::from_ref(&port), children))
        };
        let top = plan(&[("wide", port.clone())]);
        let conns = top.interfaces().connections("top").unwrap();
        let conn = &conns["elems"];
        assert_eq!(conn.slave_count, u32::MAX);
        assert_eq!(conn.total_threads, u64::from(u32::MAX));
        assert_eq!(conn.connect_bits(), u64::from(u32::MAX).pow(2));
        assert_eq!(conn.slaves().nth(1).unwrap().1, Some(1));

        check_mmap_error(
            plan(&[("wide", port.clone()), ("other", mmap_port("data"))])
                .interfaces()
                .connections("top"),
            &["slave count exceeds u32"],
        );
    }

    #[test]
    fn hmap_regions_cannot_wrap_back_to_address_zero() {
        // Each region spans 2^31 four-byte words. Exactly 2^31 fit.
        let plan = |count: u32| {
            let port = channelized(mmap_port("elems"), count, 1_u32 << 31);
            TopologyWithRtl::from(mmap_design(&[port], &[("leaf", mmap_port("data"))]))
                .interfaces()
                .connections("top")
                .map(drop)
        };
        plan(1 << 31).unwrap();
        check_mmap_error(plan((1 << 31) + 1), &["65 address bits"]);
    }

    #[test]
    fn shared_mmap_rejects_unrepresentable_routing_id_width() {
        let design = mmap_design(
            &[mmap_port("elems")],
            &[("wide", mmap_port("data")), ("other", mmap_port("data"))],
        );
        let mut state = TopologyWithRtl::from(design);
        let rtl = "module wide(output wire [4294967294:0] m_axi_data_ARID); endmodule";
        state
            .attach_module(VerilogModule::parse(rtl).unwrap())
            .unwrap();
        check_mmap_error(
            state.interfaces().connections("top"),
            &["ID width", "`elems`"],
        );
    }

    #[test]
    fn aggregate_mmap_connections_preserves_child_axi_id_width() {
        let mut program = mmap_design(&[mmap_port("elems")], &[("mid", mmap_port("data"))]);
        program.tasks.get_mut("mid").unwrap().level = TaskLevel::Upper;
        let mut state = TopologyWithRtl::from(program);
        state
            .attach_module(
                VerilogModule::parse(
                    "module mid(\n\
                     output wire [1:0] m_axi_data_ARID,\n\
                     output wire [1:0] m_axi_data_AWID,\n\
                     input wire [1:0] m_axi_data_BID,\n\
                     input wire [1:0] m_axi_data_RID\n\
                     ); endmodule",
                )
                .unwrap(),
            )
            .unwrap();

        let conns = state.interfaces().connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width, 2,
            "parent-facing ID width must be at least as wide as the child AXI port"
        );
    }

    fn nested_mmap(levels: usize, fanout: usize) -> TopologyWithRtl {
        let mut graph = mmap_design(&[mmap_port("elems")], &[("leaf", mmap_port("elems"))]);
        let mut upper = graph.tasks.remove("top").unwrap();
        let args = upper.tasks.remove("leaf").unwrap().pop().unwrap();
        graph.top = "leaf".to_owned();
        for i in 1..=levels {
            let mut task = upper.clone();
            task.tasks.insert(graph.top, vec![args.clone(); fanout]);
            graph.top = format!("layer{i}");
            graph.tasks.insert(graph.top.clone(), task);
        }
        TopologyWithRtl::from(graph)
    }

    #[test]
    fn deeply_forwarded_memory_keeps_its_leaf_threads() {
        let state = nested_mmap(4096, 1);
        let connections = state.interfaces().connections(&state.design.top).unwrap();
        assert_eq!(connections["elems"].total_threads, 1);
    }

    #[test]
    fn nested_threads_fit_each_crossbar_lane_without_wrapping() {
        // The sum reaches 2^32 with only 32 distinct upper tasks.
        let state = nested_mmap(33, 2);
        let inner = state.interfaces().connections("layer32").unwrap();
        assert_eq!(inner["elems"].total_threads, 1_u64 << 32);
        assert_eq!(inner["elems"].ports[0].threads, 1_u32 << 31);
        let outer = state.interfaces().connections("layer33").unwrap();
        assert_eq!(outer["elems"].ports[0].threads, u32::MAX);
        assert_eq!(outer["elems"].id_width, 34);
    }

    #[test]
    fn aggregate_rejects_conflicting_channel_shapes() {
        // One consumer declares channel geometry on its `d` port while
        // the other is plain: the shapes must agree across consumers.
        let state = TopologyWithRtl::from(mmap_design(
            &[],
            &[
                ("chan_leaf", hmap_port("d", 2)),
                ("plain_leaf", mmap_port("d")),
            ],
        ));
        check_mmap_error(
            state.interfaces().connections("top"),
            &["conflicting data widths or channel shapes", "plain_leaf.d"],
        );
    }

    #[track_caller]
    fn reject_mismatch(parent: Value, child: Value, expected: &[&str]) {
        let state = TopologyWithRtl::from(mmap_design(&[parent], &[("leaf", child)]));
        check_mmap_error(state.interfaces().connections("top"), expected);
    }

    #[test]
    fn aggregate_rejects_parent_child_data_width_mismatch() {
        reject_mismatch(
            typed_mmap_port("elems", "long*", 64),
            typed_mmap_port("data", "int*", 32),
            &[
                "width mismatch",
                "top.elems` declares 64 bits",
                "leaf.data` declares 32 bits",
            ],
        );
    }

    #[test]
    fn aggregate_rejects_parent_child_channel_count_mismatch() {
        reject_mismatch(
            hmap_port("elems", 2),
            hmap_port("data", 4),
            &[
                "channel-count mismatch",
                "top.elems` declares 2",
                "leaf.data` declares 4",
            ],
        );
    }

    #[test]
    fn aggregate_rejects_parent_child_channel_size_mismatch() {
        reject_mismatch(
            hmap_port("elems", 2),
            channelized(mmap_port("data"), 2, 2048),
            &[
                "channel-size mismatch",
                "top.elems` declares 1024",
                "leaf.data` declares 2048",
            ],
        );
    }

    #[test]
    fn aggregate_mmap_connections_preserves_nested_child_crossbar_id_width() {
        let mut program = nested_shared_mmap(mmap_port("elems"), "mmap");
        program.tasks.get_mut("top").unwrap().tasks.remove("leaf");
        let state = TopologyWithRtl::from(program);

        let conns = state.interfaces().connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width, 2,
            "parent-facing ID width should preserve nested child crossbar routing bits"
        );
    }

    #[test]
    fn aggregate_mmap_connections_expands_wide_child_id_for_parent_crossbar() {
        let program = nested_shared_mmap(mmap_port("elems"), "mmap");
        let state = TopologyWithRtl::from(program);

        let conns = state.interfaces().connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width, 3,
            "parent crossbar should append routing bits to the widest child AXI ID"
        );
    }
}
