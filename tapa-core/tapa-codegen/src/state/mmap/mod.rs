//! M-AXI memory-mapped connection aggregation.
//!
//! [`MMapConnection`]/[`MMapSlave`] are the crossbar-facing view of a shared
//! mmap argument: child ports bound to one argument become one slave each,
//! with channel geometry validated and nested aggregation rolled up into
//! parent-facing ID widths. The [`direct`] submodule catalogs child M-AXI
//! interfaces wired straight to a top-level mmap port.

pub mod direct;

use std::collections::BTreeMap;

use tapa_ir::task::TaskLevel;
use tapa_ir::{MemoryGeometry, Port as IrPort};
use tapa_protocol::{m_axi_compact_ports, AxiWidth, AXI_ADDR_WIDTH};
use tapa_rtl::expression::{expression_as_u32, expression_source, Expression};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::port::Port as RtlPort;
use tapa_rtl::VerilogModule;

use crate::error::CodegenError;
use crate::state::rtl_state::{routing_id_bits, TopologyWithRtl};

fn validate_mmap_channel_geometry(
    parent_task_name: &str,
    parent_port_name: &str,
    parent: &IrPort,
    child_task_name: &str,
    child_port_name: &str,
    child: &IrPort,
) -> Result<(), CodegenError> {
    let check = |field: &str, parent_value: Option<u32>, child_value: Option<u32>| match (
        parent_value,
        child_value,
    ) {
        (Some(parent_value), Some(child_value)) if parent_value != child_value => {
            Err(CodegenError::InvalidMmapConnection(format!(
                "mmap channel-{field} mismatch: \
                     `{parent_task_name}.{parent_port_name}` declares {parent_value}, but \
                     `{child_task_name}.{child_port_name}` declares {child_value}",
            )))
        }
        _ => Ok(()),
    };
    check("count", parent.chan_count, child.chan_count)?;
    check("size", parent.chan_size, child.chan_size)?;
    Ok(())
}

/// The geometry of the M-AXI bus `parent` hands `child`: `bus_width` when
/// the child presents one (see `child_mmap_summary`), else the element width.
fn merge_mmap_port_metadata(
    parent_task_name: &str,
    parent_port_name: &str,
    parent: Option<&IrPort>,
    child_task_name: &str,
    child_port_name: &str,
    child: Option<&IrPort>,
    bus_width: Option<u32>,
) -> Result<MemoryGeometry, CodegenError> {
    if let (Some(parent), Some(child)) = (parent, child) {
        if parent.width != child.width {
            return Err(CodegenError::InvalidMmapConnection(format!(
                "mmap width mismatch: `{parent_task_name}.{parent_port_name}` is {} bits, but \
                 `{child_task_name}.{child_port_name}` is {} bits",
                parent.width, child.width,
            )));
        }
        validate_mmap_channel_geometry(
            parent_task_name,
            parent_port_name,
            parent,
            child_task_name,
            child_port_name,
            child,
        )?;
    }

    let element_width = parent.or(child).map(|port| port.width).ok_or_else(|| {
        CodegenError::InvalidMmapConnection(format!(
            "no port named `{parent_port_name}` on task `{parent_task_name}` or \
             `{child_port_name}` on child `{child_task_name}` to derive the mmap data width from",
        ))
    })?;
    let data_width = bus_width.unwrap_or(element_width);
    let chan_count = parent
        .and_then(|port| port.chan_count)
        .or_else(|| child.and_then(|port| port.chan_count));
    let chan_size = parent
        .and_then(|port| port.chan_size)
        .or_else(|| child.and_then(|port| port.chan_size));
    MMapConnection::axi_geometry(
        format_args!("mmap argument `{parent_task_name}.{parent_port_name}`"),
        data_width,
        chan_count,
        chan_size,
    )
}

/// The M-AXI interfaces through which a child port reaches the
/// memory bound to it: the port itself (`None`), or each channel of an
/// upper task's hmap port, which carries that channel of the parent's hmap.
pub fn child_memory_channels(count: Option<u32>) -> impl Iterator<Item = Option<u32>> {
    (0..count.unwrap_or(1)).map(move |i| count.map(|_| i))
}

/// A child port bound to an mmap argument. An upper child's hmap
/// presents one crossbar slave per channel.
#[derive(Debug, Clone)]
pub struct MMapSlave {
    /// Child task name.
    pub task: String,
    /// Instance index within the child task's instantiation list.
    pub inst_idx: usize,
    /// Child-side port name.
    pub port: String,
    /// A plain child mmap addresses the entire memory through one port.
    pub channels: Option<u32>,
    /// The 32-bit `S*_THREADS` parameter for this port. A leaf presents
    /// one thread, an upper child presents the aggregate of its slaves.
    pub threads: u32,
    /// AXI ID width the child port presents (from its RTL module and
    /// any nested aggregation).
    pub id_width: u32,
}

/// Aggregated M-AXI memory-mapped connection info for a single argument.
#[derive(Debug, Clone)]
pub struct MMapConnection {
    /// Argument name.
    pub arg_name: String,
    /// Validated data width and optional hmap channel shape.
    pub geometry: MemoryGeometry,
    ports: Vec<MMapSlave>,
    slave_count: u32,
    slave_id_width: u32,
    id_width: u32,
    total_threads: u64,
}

impl MMapConnection {
    /// Physical crossbar regions and logical hmap offsets share the same bus.
    /// The channel selector followed by its byte offset must fit without aliasing.
    pub(crate) fn axi_geometry(
        label: impl std::fmt::Display,
        data_width: u32,
        count: Option<u32>,
        size: Option<u32>,
    ) -> Result<MemoryGeometry, CodegenError> {
        let geometry = MemoryGeometry::new(data_width, count, size)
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

    /// Size the crossbar once, before any enclosing task consumes its IDs.
    pub(crate) fn new(
        arg_name: &str,
        geometry: MemoryGeometry,
        ports: Vec<MMapSlave>,
    ) -> Result<Self, CodegenError> {
        let invalid = |reason: &str| {
            CodegenError::InvalidMmapConnection(format!("{reason} for argument `{arg_name}`"))
        };
        let mut slave_count = 0_u32;
        let mut slave_id_width = 1;
        let mut total_threads = 0;
        for slave in &ports {
            if slave.threads == 0 {
                return Err(invalid("M-AXI slave thread count is 0"));
            }
            let count = slave.channels.unwrap_or(1);
            slave_count = slave_count
                .checked_add(count)
                .ok_or_else(|| invalid("M-AXI slave count exceeds u32"))?;
            slave_id_width = slave_id_width.max(slave.id_width);
            // At most u32::MAX slaves, each with a u32 thread count.
            total_threads += u64::from(slave.threads) * u64::from(count);
        }
        if geometry.is_hmap() && slave_count == 0 {
            return Err(invalid("crossbar has no downstream connections"));
        }
        // A sole, internally shared child would need per-channel routing
        // of an already-multiplexed ID stream, unsupported by this wrapper.
        if geometry.is_hmap() && slave_count == 1 && total_threads > 1 {
            let slave = &ports[0];
            return Err(CodegenError::InvalidMmapConnection(format!(
                "hmap argument `{arg_name}` is driven only by `{}.{}`, which \
                 internally shares the mmap ({total_threads} threads); \
                 this combination is not supported",
                slave.task, slave.port
            )));
        }
        let id_width = id_width_for_slaves(slave_id_width, slave_count)
            .ok_or_else(|| invalid("M-AXI ID width including routing bits exceeds u32"))?;
        Ok(Self {
            arg_name: arg_name.to_owned(),
            geometry,
            ports,
            slave_count,
            slave_id_width,
            id_width,
            total_threads,
        })
    }

    /// Sharing and all hmaps (including single-channel ones) need a crossbar.
    pub(crate) fn needs_crossbar(&self) -> bool {
        self.slave_count > 1 || self.geometry.is_hmap()
    }

    /// Expand hmap channels only when emitting wires, in child port order.
    pub fn slaves(&self) -> impl Iterator<Item = (&MMapSlave, Option<u32>)> {
        self.ports.iter().flat_map(|slave| {
            child_memory_channels(slave.channels).map(move |channel| (slave, channel))
        })
    }

    /// One bit per master/slave pair in each `M_CONNECT` mask.
    pub(crate) fn connect_bits(&self) -> u64 {
        u64::from(self.slave_count) * u64::from(self.channel_count())
    }

    /// Parent-facing AXI ID width, including the routing bits.
    #[must_use]
    pub fn id_width(&self) -> u32 {
        self.id_width
    }

    /// All slave wires carry the widest child ID.
    pub fn slave_id_width(&self) -> u32 {
        self.slave_id_width
    }

    /// Crossbar slave count, independent of each slave's thread count.
    #[must_use]
    pub fn slave_count(&self) -> u32 {
        self.slave_count
    }

    /// Upstream channel count; a plain mmap behaves as one channel.
    #[must_use]
    pub fn channel_count(&self) -> u32 {
        self.geometry.channel_count()
    }

    /// Sum of the per-slave thread parameters, before packing this
    /// interface into one lane of its parent's crossbar.
    #[must_use]
    pub fn total_threads(&self) -> u64 {
        self.total_threads
    }

    /// `axi_crossbar_{rd,wr}.v` slices 32 bits per slave. Larger counts
    /// have the same effect as the largest encodable one because
    /// `axi_crossbar_addr.v` limits active threads to `S_ACCEPT`.
    fn parent_threads(&self) -> u32 {
        u32::try_from(self.total_threads()).unwrap_or(u32::MAX)
    }
}

type MmapPlans<'g> = BTreeMap<&'g str, BTreeMap<String, MMapConnection>>;

impl TopologyWithRtl {
    /// Aggregate M-AXI `MMapConnection` data from topology instances.
    ///
    /// For each upper-level task, collects all mmap/`async_mmap` arguments
    /// from child instances and groups them by argument name.
    pub fn aggregate_mmap_connections(
        &self,
        task_name: &str,
    ) -> Result<BTreeMap<String, MMapConnection>, CodegenError> {
        self.plan_mmaps([task_name])?
            .remove(task_name)
            .ok_or_else(|| CodegenError::TaskNotFound(task_name.to_owned()))
    }

    /// Aggregate each task once from the original HLS interfaces, before
    /// generation replaces any of the upper modules.
    pub(crate) fn plan_mmaps<'g>(
        &'g self,
        roots: impl IntoIterator<Item = &'g str>,
    ) -> Result<MmapPlans<'g>, CodegenError> {
        self.data_design()
            .try_summarize_hierarchy(roots, |name, task, done| self.task_mmaps(name, task, done))
    }

    fn task_mmaps(
        &self,
        task_name: &str,
        task: &tapa_ir::Task,
        done: &MmapPlans<'_>,
    ) -> Result<BTreeMap<String, MMapConnection>, CodegenError> {
        let mut groups = BTreeMap::new();

        for (child_task_name, inst_idx, child_port_name, arg) in task.arguments() {
            if !arg.cat.is_mmap_like() {
                continue;
            }

            let child = self.data_design().tasks.get(child_task_name);
            let port = child.and_then(|task| task.port(child_port_name));
            let upper = child
                .filter(|task| task.level == TaskLevel::Upper)
                .and_then(|_| done.get(child_task_name));
            let (child_id_width, child_threads, child_bus_width) =
                self.child_mmap_summary(child_task_name, child_port_name, upper);

            // Group by parent scope arg name, not child port name. An
            // mmap never binds a constant, so an unnamed one has no
            // connection to record.
            let Some(parent_arg_name) = arg.name() else {
                continue;
            };
            let parent_port = task.port(parent_arg_name);

            let geometry = merge_mmap_port_metadata(
                task_name,
                parent_arg_name,
                parent_port,
                child_task_name,
                child_port_name,
                port,
                child_bus_width,
            )?;
            let (existing, slaves) = groups
                .entry(parent_arg_name)
                .or_insert_with(|| (geometry, Vec::new()));
            if existing.data_width() != geometry.data_width() {
                return Err(CodegenError::InvalidMmapConnection(format!(
                    "mmap argument `{task_name}.{parent_arg_name}` has conflicting data \
                     widths: {} vs {} at `{child_task_name}.{child_port_name}`",
                    existing.data_width(),
                    geometry.data_width()
                )));
            }
            if existing.channels() != geometry.channels() {
                return Err(CodegenError::InvalidMmapConnection(format!(
                    "mmap argument `{task_name}.{parent_arg_name}` has conflicting \
                     channel shapes: {:?} vs {:?} at `{child_task_name}.{child_port_name}`",
                    existing.channels(),
                    geometry.channels()
                )));
            }
            slaves.push(MMapSlave {
                task: child_task_name.to_owned(),
                inst_idx,
                port: child_port_name.to_owned(),
                channels: port.and_then(|port| port.chan_count),
                threads: child_threads,
                id_width: child_id_width,
            });
        }

        groups
            .into_iter()
            .map(|(name, (geometry, slaves))| {
                let conn = MMapConnection::new(name, geometry, slaves)?;
                Ok((name.to_owned(), conn))
            })
            .collect()
    }

    /// The `(id_width, threads, bus_width)` a child port presents to its
    /// parent: the RTL module's AXI ID port width combined with the child's
    /// own nested aggregation (an upper child sharing the mmap internally
    /// presents its aggregated totals; a leaf presents 1 thread). The bus
    /// width is the data width of a leaf's own M-AXI port as its RTL
    /// declares it, which HLS rounds up to a power of two bytes, as AXI
    /// requires (a 96-bit element gets a 128-bit bus), or an upper child's
    /// aggregated one; `None` for a leaf without M-AXI ports, an
    /// `async_mmap` whose bridge moves whole elements.
    fn child_mmap_summary(
        &self,
        child_task_name: &str,
        child_port_name: &str,
        upper: Option<&BTreeMap<String, MMapConnection>>,
    ) -> (u32, u32, Option<u32>) {
        let child_port = sanitize_array_name(child_port_name);
        let prefix = format!("m_axi_{child_port}");
        // Planning policy: fold the ID-port widths with `max` for a safe
        // upper estimate (ID wires that are too narrow would corrupt
        // routing; wider ones cost a few bits). Absent modules and symbolic
        // widths fall back to the single-bit minimum.
        let module_id_width = self
            .module_map
            .get(child_task_name)
            .and_then(|module| {
                rtl_m_axi_id_widths(&module.inner, &prefix)
                    .into_iter()
                    .filter_map(|(_, _, width)| width)
                    .max()
            })
            .unwrap_or(1);

        let (nested_id_width, threads, bus_width) = if let Some(upper) = upper {
            upper.get(child_port_name).map_or((1, 1, None), |conn| {
                (
                    conn.id_width(),
                    conn.parent_threads(),
                    Some(conn.geometry.data_width()),
                )
            })
        } else {
            let bus_width = self
                .module_map
                .get(child_task_name)
                .and_then(|module| rtl_m_axi_data_width(&module.inner, &prefix));
            (1, 1, bus_width)
        };
        (module_id_width.max(nested_id_width), threads, bus_width)
    }
}

/// Compute the parent-facing AXI ID width: the child's own ID width
/// (`child_id_width`, at least 1) plus the routing bits needed to
/// distinguish the `n` crossbar slaves.
fn id_width_for_slaves(child_id_width: u32, n: u32) -> Option<u32> {
    child_id_width.checked_add(routing_id_bits(n))
}

/// The ID ports declared on `module` under the compact M-AXI `prefix`, each
/// paired with its resolved bit width (`None` when the width expression is
/// symbolic beyond a parameter default).
///
/// The folding policy is deliberately left to the caller — connection
/// *planning* (`child_mmap_summary`) takes the `max` for a safe upper
/// estimate, while direct-interface *validation* (`direct` submodule)
/// requires every listed width to resolve to one identical value. What must
/// not diverge between callers is *which* ports count as ID ports and how
/// widths are resolved, so both go through this helper.
fn rtl_m_axi_id_widths<'m>(
    module: &'m VerilogModule,
    prefix: &str,
) -> Vec<(&'static str, &'m RtlPort, Option<u32>)> {
    m_axi_compact_ports()
        .filter(|port| matches!(port.width_rule(), AxiWidth::Id))
        .filter_map(|entry| {
            let suffix = entry.suffix;
            let port = module.find_port(&format!("{prefix}{suffix}"))?;
            Some((suffix, port, resolve_rtl_port_width(module, port)))
        })
        .collect()
}

/// The width of the data ports `module` declares under the compact M-AXI
/// `prefix`, if it has any and their width resolves.
fn rtl_m_axi_data_width(module: &VerilogModule, prefix: &str) -> Option<u32> {
    m_axi_compact_ports()
        .filter(|port| matches!(port.width_rule(), AxiWidth::Data))
        .find_map(|entry| module.find_port(&format!("{prefix}{}", entry.suffix)))
        .and_then(|port| resolve_rtl_port_width(module, port))
}

fn resolve_rtl_port_width(module: &VerilogModule, port: &RtlPort) -> Option<u32> {
    let Some(width) = &port.width else {
        return Some(1);
    };
    let msb = resolve_width_endpoint(module, &width.msb)?;
    let lsb = resolve_width_endpoint(module, &width.lsb)?;
    msb.abs_diff(lsb).checked_add(1)
}

fn resolve_width_endpoint(module: &VerilogModule, expression: &Expression) -> Option<u32> {
    if let Some(value) = expression_as_u32(expression) {
        return Some(value);
    }
    let source = expression_source(expression).replace(' ', "");
    source.strip_suffix("-1").map_or_else(
        || resolve_parameter_default(module, &source),
        |parameter| resolve_parameter_default(module, parameter)?.checked_sub(1),
    )
}

fn resolve_parameter_default(module: &VerilogModule, name: &str) -> Option<u32> {
    let parameter = module
        .parameters
        .iter()
        .find(|parameter| parameter.name == name)?;
    expression_as_u32(&parameter.default)
}

#[cfg(test)]
mod tests {
    use tapa_ir::Design;
    use tapa_rtl::VerilogModule;

    use super::*;

    /// The shared mmap fixture port: `float*`/32-bit with no channel
    /// geometry. Tests override the 1-2 fields that make a parent-child
    /// connection invalid.
    fn mmap_port(name: &str) -> serde_json::Value {
        serde_json::json!({"cat": "mmap", "name": name, "type": "float*", "width": 32})
    }

    /// The shared reject-fixture design: `top` owns `parent_ports` and
    /// forwards its `elems` mmap argument to one leaf child per
    /// `(name, port)` entry, each bound under its own port name.
    fn mmap_design(
        parent_ports: &[serde_json::Value],
        children: &[(&str, serde_json::Value)],
    ) -> Design {
        let bindings: serde_json::Map<String, serde_json::Value> = children
            .iter()
            .map(|(name, port)| {
                (
                    (*name).to_string(),
                    serde_json::json!([{
                        "args": {port["name"].as_str().unwrap(): {"arg": "elems", "cat": "mmap"}}
                    }]),
                )
            })
            .collect();
        let mut tasks = serde_json::json!({
            "top": {
                "readable_name": "top",
                "level": "upper",
                "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                "synth": "hls",
                "ports": parent_ports,
                "tasks": bindings,
                "fifos": {}
            }
        });
        for (name, port) in children {
            tasks[*name] = serde_json::json!({
                "readable_name": name,
                "level": "lower",
                "srcs": [format!("{name}.cpp")], "include_dirs": [], "defines": [],
                "synth": "hls",
                "ports": [port],
                "tasks": {},
                "fifos": {}
            });
        }
        crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": tasks,
        }))
    }

    #[test]
    fn id_width_calculation() {
        for (count, width) in [(0, 1), (1, 1), (2, 2), (3, 3), (4, 3), (7, 4), (8, 4)] {
            assert_eq!(id_width_for_slaves(1, count), Some(width));
        }
    }

    #[test]
    fn channelized_children_count_all_slaves_without_expanding_the_graph() {
        let mut port = mmap_port("elems");
        port["chan_count"] = u32::MAX.into();
        port["chan_size"] = 1024.into();
        let plan = |children: &[(&str, serde_json::Value)]| {
            TopologyWithRtl::new(mmap_design(std::slice::from_ref(&port), children))
                .aggregate_mmap_connections("top")
        };
        let conns = plan(&[("wide", port.clone())]).unwrap();
        let conn = &conns["elems"];
        assert_eq!(conn.slave_count(), u32::MAX);
        assert_eq!(conn.total_threads(), u64::from(u32::MAX));
        assert_eq!(conn.connect_bits(), u64::from(u32::MAX).pow(2));
        assert_eq!(conn.slaves().nth(1).unwrap().1, Some(1));

        let err = plan(&[("wide", port.clone()), ("other", mmap_port("data"))]).unwrap_err();
        assert!(err.to_string().contains("slave count exceeds u32"), "{err}");
    }

    #[test]
    fn hmap_regions_cannot_wrap_back_to_address_zero() {
        // Each region spans 2^31 four-byte words. Exactly 2^31 fit.
        let plan = |count: u32| {
            let mut port = mmap_port("elems");
            port["chan_size"] = (1_u32 << 31).into();
            port["chan_count"] = count.into();
            TopologyWithRtl::new(mmap_design(&[port], &[("leaf", mmap_port("data"))]))
                .aggregate_mmap_connections("top")
        };
        plan(1 << 31).unwrap();
        let err = plan((1 << 31) + 1).unwrap_err();
        assert!(err.to_string().contains("65 address bits"), "{err}");
    }

    #[test]
    fn shared_mmap_rejects_unrepresentable_routing_id_width() {
        let design = mmap_design(
            &[mmap_port("elems")],
            &[("wide", mmap_port("data")), ("other", mmap_port("data"))],
        );
        let mut state = TopologyWithRtl::new(design);
        let rtl = "module wide(output wire [4294967294:0] m_axi_data_ARID); endmodule";
        state
            .attach_module("wide", VerilogModule::parse(rtl).unwrap())
            .unwrap();
        let err = state.aggregate_mmap_connections("top").unwrap_err();
        assert!(
            matches!(err, CodegenError::InvalidMmapConnection(ref message)
                  if message.contains("ID width") && message.contains("`elems`")),
            "{err}"
        );
    }

    #[test]
    fn aggregate_mmap_connections_preserves_child_axi_id_width() {
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper",
                    "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "elems", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}]
                    },
                    "fifos": {}
                },
                "mid": {
                    "readable_name": "mid",
                    "level": "upper",
                    "srcs": ["mid.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "data", "type": "float*", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let mut state = TopologyWithRtl::new(program);
        state
            .attach_module(
                "mid",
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

        let conns = state.aggregate_mmap_connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width(),
            2,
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
        TopologyWithRtl::new(graph)
    }

    #[test]
    fn deeply_forwarded_memory_keeps_its_leaf_threads() {
        let state = nested_mmap(4096, 1);
        let connections = state.aggregate_mmap_connections(&state.design.top).unwrap();
        assert_eq!(connections["elems"].total_threads(), 1);
    }

    #[test]
    fn nested_threads_fit_each_crossbar_lane_without_wrapping() {
        // The sum reaches 2^32 with only 32 distinct upper tasks.
        let state = nested_mmap(33, 2);
        let inner = state.aggregate_mmap_connections("layer32").unwrap();
        assert_eq!(inner["elems"].total_threads(), 1_u64 << 32);
        assert_eq!(inner["elems"].ports[0].threads, 1_u32 << 31);
        let outer = state.aggregate_mmap_connections("layer33").unwrap();
        assert_eq!(outer["elems"].ports[0].threads, u32::MAX);
        assert_eq!(outer["elems"].id_width(), 34);
    }

    #[test]
    fn aggregate_propagates_nested_slave_threads() {
        // Top shares elems between a leaf and an upper child which
        // internally shares its data port between two leaves.
        let mut program = mmap_design(
            &[mmap_port("elems")],
            &[("leaf", mmap_port("d")), ("mid", mmap_port("data"))],
        );
        let mut leaf = program.tasks["top"].tasks["leaf"][0].clone();
        leaf.args.insert(
            "d".into(),
            tapa_ir::Arg::named("data", tapa_ir::ArgCategory::Mmap),
        );
        let mid = program.tasks.get_mut("mid").unwrap();
        mid.level = TaskLevel::Upper;
        mid.tasks.insert("leaf".into(), vec![leaf; 2]);
        let state = TopologyWithRtl::new(program);

        let mid_conns = state.aggregate_mmap_connections("mid").unwrap();
        let mid_threads: Vec<u32> = mid_conns["data"].ports.iter().map(|s| s.threads).collect();
        assert_eq!(mid_threads, vec![1, 1]);

        let top_conns = state.aggregate_mmap_connections("top").unwrap();
        let conn = &top_conns["elems"];
        assert_eq!(conn.slave_count(), 2, "two slave ports at top level");
        // Task iteration is alphabetical: `leaf` (1 thread) then `mid`
        // (2 aggregated threads).
        let threads: Vec<u32> = conn.ports.iter().map(|s| s.threads).collect();
        assert_eq!(threads, vec![1, 2]);
    }

    #[test]
    fn aggregate_rejects_hmap_with_internally_shared_child() {
        // A single hmap child port whose task internally shares the
        // mmap: unsupported, rejected at aggregation time.
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper",
                    "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "elems", "type": "float*", "width": 32,
                         "chan_count": 2, "chan_size": 1024}
                    ],
                    "tasks": {
                        "mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}]
                    },
                    "fifos": {}
                },
                "mid": {
                    "readable_name": "mid",
                    "level": "upper",
                    "srcs": ["mid.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "data", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "leaf": [
                            {"args": {"d": {"arg": "data", "cat": "mmap"}}},
                            {"args": {"d": {"arg": "data", "cat": "mmap"}}}
                        ]
                    },
                    "fifos": {}
                },
                "leaf": {
                    "readable_name": "leaf",
                    "level": "lower",
                    "srcs": ["leaf.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "d", "type": "float*", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let state = TopologyWithRtl::new(program);
        let result = state.aggregate_mmap_connections("top");
        assert!(
            matches!(result, Err(CodegenError::InvalidMmapConnection(_))),
            "got: {result:?}"
        );
    }

    #[test]
    fn aggregate_rejects_conflicting_channel_shapes() {
        // One consumer declares channel geometry on its `d` port while
        // the other is plain: the shapes must agree across consumers.
        let mut chan_port = mmap_port("d");
        chan_port["chan_count"] = serde_json::json!(2);
        chan_port["chan_size"] = serde_json::json!(1024);
        let state = TopologyWithRtl::new(mmap_design(
            &[],
            &[("chan_leaf", chan_port), ("plain_leaf", mmap_port("d"))],
        ));
        let result = state.aggregate_mmap_connections("top");
        assert!(
            matches!(result, Err(CodegenError::InvalidMmapConnection(_))),
            "got: {result:?}"
        );
    }

    #[test]
    fn aggregate_rejects_parent_child_data_width_mismatch() {
        let mut parent = mmap_port("elems");
        parent["type"] = serde_json::json!("long*");
        parent["width"] = serde_json::json!(64);
        let mut child = mmap_port("data");
        child["type"] = serde_json::json!("int*");
        let state = TopologyWithRtl::new(mmap_design(&[parent], &[("leaf", child)]));

        let err = state
            .aggregate_mmap_connections("top")
            .expect_err("mismatched AXI widths must be rejected");
        assert!(err.to_string().contains("64 bits"), "got: {err}");
        assert!(err.to_string().contains("32 bits"), "got: {err}");
    }

    #[test]
    fn aggregate_rejects_parent_child_channel_count_mismatch() {
        let mut parent = mmap_port("elems");
        parent["chan_count"] = serde_json::json!(2);
        parent["chan_size"] = serde_json::json!(1024);
        let mut child = mmap_port("data");
        child["chan_count"] = serde_json::json!(4);
        child["chan_size"] = serde_json::json!(1024);
        let state = TopologyWithRtl::new(mmap_design(&[parent], &[("leaf", child)]));

        let err = state
            .aggregate_mmap_connections("top")
            .expect_err("mismatched channel counts must be rejected");
        assert!(err.to_string().contains("channel-count mismatch"));
        assert!(err.to_string().contains("top.elems` declares 2"));
        assert!(err.to_string().contains("leaf.data` declares 4"));
    }

    #[test]
    fn aggregate_rejects_parent_child_channel_size_mismatch() {
        let mut parent = mmap_port("elems");
        parent["chan_count"] = serde_json::json!(2);
        parent["chan_size"] = serde_json::json!(1024);
        let mut child = mmap_port("data");
        child["chan_count"] = serde_json::json!(2);
        child["chan_size"] = serde_json::json!(2048);
        let state = TopologyWithRtl::new(mmap_design(&[parent], &[("leaf", child)]));

        let err = state
            .aggregate_mmap_connections("top")
            .expect_err("mismatched channel sizes must be rejected");
        assert!(err.to_string().contains("channel-size mismatch"));
        assert!(err.to_string().contains("top.elems` declares 1024"));
        assert!(err.to_string().contains("leaf.data` declares 2048"));
    }

    #[test]
    fn aggregate_mmap_connections_preserves_nested_child_crossbar_id_width() {
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper",
                    "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "elems", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}]
                    },
                    "fifos": {}
                },
                "mid": {
                    "readable_name": "mid",
                    "level": "upper",
                    "srcs": ["mid.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "data", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "leaf": [
                            {"args": {"mmap": {"arg": "data", "cat": "mmap"}}},
                            {"args": {"mmap": {"arg": "data", "cat": "mmap"}}}
                        ]
                    },
                    "fifos": {}
                },
                "leaf": {
                    "readable_name": "leaf",
                    "level": "lower",
                    "srcs": ["leaf.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "mmap", "type": "float*", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let state = TopologyWithRtl::new(program);

        let conns = state.aggregate_mmap_connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width(),
            2,
            "parent-facing ID width should preserve nested child crossbar routing bits"
        );
    }

    #[test]
    fn aggregate_mmap_connections_expands_wide_child_id_for_parent_crossbar() {
        let program = crate::design_from_fixture_json(serde_json::json!({
            "top": "top",
            "target": "xilinx-hls",
            "tasks": {
                "top": {
                    "readable_name": "top",
                    "level": "upper",
                    "srcs": ["top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "elems", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}],
                        "leaf": [{"args": {"mmap": {"arg": "elems", "cat": "mmap"}}}]
                    },
                    "fifos": {}
                },
                "mid": {
                    "readable_name": "mid",
                    "level": "upper",
                    "srcs": ["mid.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "data", "type": "float*", "width": 32}
                    ],
                    "tasks": {
                        "leaf": [
                            {"args": {"mmap": {"arg": "data", "cat": "mmap"}}},
                            {"args": {"mmap": {"arg": "data", "cat": "mmap"}}}
                        ]
                    },
                    "fifos": {}
                },
                "leaf": {
                    "readable_name": "leaf",
                    "level": "lower",
                    "srcs": ["leaf.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "mmap", "name": "mmap", "type": "float*", "width": 32}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let state = TopologyWithRtl::new(program);

        let conns = state.aggregate_mmap_connections("top").unwrap();
        assert_eq!(
            conns["elems"].id_width(),
            3,
            "parent crossbar should append routing bits to the widest child AXI ID"
        );
    }
}
