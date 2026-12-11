//! M-AXI port generation and parameterized AXI crossbar emission.

use tapa_protocol::{
    m_axi_compact_ports, m_axi_compact_suffixes, m_axi_ports, AxiPort, AxiWidth, PortDir,
    AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK, HANDSHAKE_RST, M_AXI_MAX_OUTSTANDING,
    M_AXI_PREFIX,
};
use tapa_rtl::builder::{ContinuousAssign, Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{Direction, Port};

use super::{child_memory_interface, port_with_width, width_wire, OPTIONAL_AXI_ADDRESS_PORTS};
use crate::error::CodegenError;
use crate::passes::children;
use crate::rtl_state::MMapConnection;
use crate::state::views::{ModuleTable, OutputSet};

/// Add M-AXI ports for a single memory-mapped argument to a module.
///
/// Iterates all AXI channels (AR, AW, B, R, W) and their sub-ports,
/// adding properly-typed ports to the module.
pub(crate) fn add_m_axi_ports(
    module: &mut MutableModule,
    name: &str,
    data_width: u32,
    addr_width: u32,
) {
    add_m_axi_ports_with_id_width(module, name, data_width, addr_width, AXI_ID_WIDTH);
}

/// Add M-AXI ports with an explicit AXI ID width.
pub fn add_m_axi_ports_with_id_width(
    module: &mut MutableModule,
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) {
    for port in build_m_axi_ports(name, data_width, addr_width, id_width) {
        let _ = module.add_port(port);
    }
}

/// The ordered AXI declarations shared by generated fabric and custom RTL shells.
pub(crate) fn build_m_axi_ports(
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) -> Vec<Port> {
    let prefix = format!("{M_AXI_PREFIX}{}", sanitize_array_name(name));
    let mut ports = Vec::new();

    for entry in m_axi_ports() {
        let port_name = format!("{prefix}{}", entry.suffix);
        let direction = match entry.direction {
            PortDir::Output => Direction::Output,
            PortDir::Input => Direction::Input,
        };
        let width = entry.width(data_width, addr_width, id_width);
        ports.push(port_with_width(port_name, direction, width));
    }
    ports
}

/// Determine if an AXI crossbar is needed for an mmap connection:
/// multiple child ports share the argument, or the port is an hmap
/// (any explicit channel count, including 1).
pub(crate) fn needs_crossbar(conn: &MMapConnection) -> bool {
    conn.thread_count() > 1 || conn.geometry.is_hmap()
}

/// Build crossbar module name: `axi_crossbar_{slaves}x{channels}`.
pub(crate) fn crossbar_module_name(conn: &MMapConnection) -> String {
    format!(
        "axi_crossbar_{}x{}",
        conn.thread_count(),
        conn.channel_count()
    )
}

/// Internal wire prefix for a crossbar slave-side child connection.
pub(crate) fn crossbar_slave_prefix(arg_name: &str, slave_idx: usize) -> String {
    format!(
        "{M_AXI_PREFIX}{}_s{slave_idx}",
        sanitize_array_name(arg_name)
    )
}

/// A plain mmap has one unindexed master. Hmaps index every channel,
/// including the single-channel case.
fn master_ports(conn: &MMapConnection) -> impl Iterator<Item = (u32, String)> + '_ {
    (0..conn.channel_count()).map(|idx| {
        let channel = conn.geometry.is_hmap().then_some(idx);
        (idx, child_memory_interface(&conn.arg_name, channel))
    })
}

fn crossbar_master_addr_raw(port: &str, suffix: &str) -> String {
    format!("{M_AXI_PREFIX}{port}{suffix}_raw")
}

/// The start of this region in the parent's zero-based address space.
/// A plain mmap uses one region covering the entire address bus.
pub(super) fn channel_base(channel: u32, addr_width: u32) -> Expr {
    let base = u64::from(channel).checked_shl(addr_width).unwrap_or(0);
    Expr::lit(format!("{AXI_ADDR_WIDTH}'d{base}"))
}

/// Build crossbar parameter arguments for a validated connection.
pub(crate) fn build_crossbar_params(conn: &MMapConnection) -> Vec<ParamArg> {
    let addr_width = conn.geometry.channel_addr_width().unwrap_or(AXI_ADDR_WIDTH);
    let mut params = vec![
        ParamArg::new(
            "DATA_WIDTH",
            Expr::int(u64::from(conn.geometry.data_width())),
        ),
        ParamArg::new("ADDR_WIDTH", Expr::int(u64::from(AXI_ADDR_WIDTH))),
        ParamArg::new("S_ID_WIDTH", Expr::int(u64::from(conn.slave_id_width()))),
        ParamArg::new("M_ID_WIDTH", Expr::int(u64::from(conn.id_width()))),
    ];

    for idx in 0..conn.channel_count() {
        params.push(ParamArg::new(
            format!("M{idx:02}_BASE_ADDR"),
            channel_base(idx, addr_width),
        ));
        params.push(ParamArg::new(
            format!("M{idx:02}_ADDR_WIDTH"),
            Expr::int(u64::from(addr_width)),
        ));
        params.push(ParamArg::new(
            format!("M{idx:02}_ISSUE"),
            Expr::int(u64::from(M_AXI_MAX_OUTSTANDING)),
        ));
    }

    // Per-slave thread parameters: a leaf slave tracks 1 in-flight
    // thread; an upper child that internally shares the mmap needs its
    // aggregated total so the crossbar can track every outstanding ID.
    for (idx, slave) in conn.slaves.iter().enumerate() {
        params.push(ParamArg::new(
            format!("S{idx:02}_THREADS"),
            Expr::int(u64::from(slave.threads)),
        ));
    }

    params
}

/// Downstream crossbar wires use the compact interface with the slave ID width.
fn compact_widths(data_width: u32, id_width: u32) -> impl Iterator<Item = (&'static str, u32)> {
    m_axi_compact_ports().map(move |port| {
        (
            port.suffix,
            port.width(data_width, AXI_ADDR_WIDTH, id_width),
        )
    })
}

/// Build a crossbar instance for a validated connection.
pub(crate) fn build_crossbar_instance(conn: &MMapConnection) -> ModuleInstance {
    let module_name = crossbar_module_name(conn);
    let arg_name = sanitize_array_name(&conn.arg_name);
    let instance_name = format!("axi_crossbar__{arg_name}");
    let params = build_crossbar_params(conn);

    let mut ports = vec![
        PortArg::new("clk", Expr::ident(HANDSHAKE_CLK)),
        PortArg::new("rst", Expr::ident(HANDSHAKE_RST)),
    ];

    // Upstream master ports.
    for (channel_idx, name) in master_ports(conn) {
        for port in m_axi_compact_ports() {
            let suffix = port.suffix;
            let signal =
                if conn.geometry.is_hmap() && matches!(port.width_rule(), AxiWidth::Address) {
                    crossbar_master_addr_raw(&name, suffix)
                } else {
                    format!("{M_AXI_PREFIX}{name}{suffix}")
                };
            ports.push(PortArg::new(
                format!("m{channel_idx:02}{suffix}"),
                Expr::ident(signal),
            ));
        }
    }

    // Downstream slave ports — wire to internal per-child signals.
    for slave_idx in 0..conn.slaves.len() {
        let s_wire_prefix = crossbar_slave_prefix(&arg_name, slave_idx);
        for suffix in m_axi_compact_suffixes() {
            ports.push(PortArg::new(
                format!("s{slave_idx:02}{suffix}"),
                Expr::ident(format!("{s_wire_prefix}{suffix}")),
            ));
        }
    }

    ModuleInstance::new(module_name, instance_name)
        .with_params(params)
        .with_ports(ports)
}

/// Validate an mmap connection before crossbar generation.
/// Address bits of the smallest region `axi_crossbar_addr.v` decodes: it
/// rejects an `M_ADDR_WIDTH` below 12, and one of 0 disables the region.
const CROSSBAR_MIN_ADDR_WIDTH: u32 = 12;

pub(crate) fn validate_mmap_connection(conn: &MMapConnection) -> Result<(), CodegenError> {
    if conn.slaves.iter().any(|slave| slave.threads == 0) {
        return Err(CodegenError::InvalidMmapConnection(format!(
            "M-AXI slave thread count is 0 for argument `{}`",
            conn.arg_name
        )));
    }
    if needs_crossbar(conn) && conn.slaves.is_empty() {
        return Err(CodegenError::InvalidMmapConnection(format!(
            "crossbar has no downstream connections for argument `{}`",
            conn.arg_name
        )));
    }
    // The crossbar decodes each hmap channel as one region.
    if let Some(width) = conn.geometry.channel_addr_width() {
        if width < CROSSBAR_MIN_ADDR_WIDTH {
            return Err(CodegenError::InvalidMmapConnection(format!(
                "hmap `{}` has {}-byte channels; its M-AXI crossbar decodes \
                 channels of at least {} bytes (chan_size * sizeof(T))",
                conn.arg_name,
                1u64 << width,
                1u64 << CROSSBAR_MIN_ADDR_WIDTH
            )));
        }
    }
    Ok(())
}

/// Generate auxiliary crossbar RTL file content.
///
/// Produces a parameterized crossbar module with port declarations
/// for all upstream master and downstream slave AXI channels.
pub(crate) fn generate_crossbar_rtl(conn: &MMapConnection) -> String {
    let module_name = crossbar_module_name(conn);
    let slaves = conn.thread_count();
    let channels = conn.channel_count();

    let mut params: Vec<String> = vec![
        "parameter DATA_WIDTH = 32".to_string(),
        format!("parameter ADDR_WIDTH = {AXI_ADDR_WIDTH}"),
        format!("parameter S_ID_WIDTH = {AXI_ID_WIDTH}"),
        format!("parameter M_ID_WIDTH = S_ID_WIDTH+$clog2({slaves})"),
    ];
    for idx in 0..channels {
        params.push(format!("parameter M{idx:02}_BASE_ADDR = 0"));
        params.push(format!("parameter M{idx:02}_ADDR_WIDTH = ADDR_WIDTH"));
        params.push(format!(
            "parameter M{idx:02}_ISSUE = {M_AXI_MAX_OUTSTANDING}"
        ));
    }
    for idx in 0..slaves {
        params.push(format!("parameter S{idx:02}_THREADS = 1"));
    }

    let mut ports: Vec<String> = vec!["input wire clk".to_string(), "input wire rst".to_string()];
    let master = crossbar_side(&mut ports, channels, true);
    let slave = crossbar_side(&mut ports, slaves, false);

    let m_base_addr = indexed_list("M", channels, "_BASE_ADDR");
    let m_addr_width = indexed_list("M", channels, "_ADDR_WIDTH");
    let m_issue = indexed_list("M", channels, "_ISSUE");
    let s_threads = indexed_list("S", slaves, "_THREADS");
    let connect_bits = channels * slaves;

    let axi_params: Vec<String> = vec![
        format!(".S_COUNT({slaves})"),
        format!(".M_COUNT({channels})"),
        ".DATA_WIDTH(DATA_WIDTH)".to_string(),
        ".ADDR_WIDTH(ADDR_WIDTH)".to_string(),
        ".S_ID_WIDTH(S_ID_WIDTH)".to_string(),
        ".M_ID_WIDTH(M_ID_WIDTH)".to_string(),
        format!(".S_THREADS({{{s_threads}}})"),
        format!(".S_ACCEPT({{{slaves}{{32'd{M_AXI_MAX_OUTSTANDING}}}}})"),
        ".M_REGIONS(1)".to_string(),
        format!(".M_BASE_ADDR({{{m_base_addr}}})"),
        format!(".M_ADDR_WIDTH({{{m_addr_width}}})"),
        format!(".M_CONNECT_READ({{{connect_bits}{{1'b1}}}})"),
        format!(".M_CONNECT_WRITE({{{connect_bits}{{1'b1}}}})"),
        format!(".M_ISSUE({{{m_issue}}})"),
    ];

    let mut axi_ports: Vec<String> = vec![".clk(clk)".to_string(), ".rst(rst)".to_string()];

    axi_ports.extend(slave);
    axi_ports.extend(master);
    axi_ports.push(format!(".s_axi_awuser({slaves}'b0)"));
    axi_ports.push(format!(".s_axi_wuser({slaves}'b0)"));
    axi_ports.push(format!(".s_axi_aruser({slaves}'b0)"));
    axi_ports.push(".m_axi_awregion()".to_string());
    axi_ports.push(".m_axi_awuser()".to_string());
    axi_ports.push(".m_axi_arregion()".to_string());
    axi_ports.push(".m_axi_aruser()".to_string());
    axi_ports.push(".s_axi_buser()".to_string());
    axi_ports.push(".s_axi_ruser()".to_string());
    axi_ports.push(format!(".m_axi_buser({channels}'b0)"));
    axi_ports.push(format!(".m_axi_ruser({channels}'b0)"));

    format!(
        "\
// Auto-generated AXI crossbar: {slaves} slaves x {channels} channels
module {module_name} #(
{params}
) (
{ports}
);

axi_crossbar #(
{axi_params}
) xbar (
{axi_ports}
);

endmodule //{module_name}",
        params = join_indented(&params),
        ports = join_indented(&ports),
        axi_params = join_indented(&axi_params),
        axi_ports = join_indented(&axi_ports),
    )
}

/// Declare a side of the wrapper and connect the packed ports of the core.
/// The crossbar drives the master's outputs and the slave's inputs.
fn crossbar_side(ports: &mut Vec<String>, count: u32, master: bool) -> Vec<String> {
    let (side, driven, id_width) = if master {
        ("m", PortDir::Output, "M_ID_WIDTH")
    } else {
        ("s", PortDir::Input, "S_ID_WIDTH")
    };
    for idx in 0..count {
        for port in m_axi_compact_ports() {
            let direction = if port.direction == driven {
                "output"
            } else {
                "input"
            };
            let range = crossbar_port_range(port, id_width);
            ports.push(format!(
                "{direction} wire{range} {side}{idx:02}{}",
                port.suffix
            ));
        }
    }
    let mut args = Vec::new();
    for (name, value) in OPTIONAL_AXI_ADDRESS_PORTS {
        let tie = if master {
            String::new()
        } else {
            format!("{{{count}{{{value}}}}}")
        };
        args.push(format!(".{side}_axi_{name}({tie})"));
    }
    for suffix in m_axi_compact_suffixes() {
        let signal = concat_ports(side, count, suffix);
        let name = suffix.trim_start_matches('_').to_ascii_lowercase();
        args.push(format!(".{side}_axi_{name}({signal})"));
    }
    args
}

/// Join pre-rendered declaration strings with two-space indent and commas.
fn join_indented(items: &[String]) -> String {
    format!("  {}", items.join(",\n  "))
}

fn crossbar_port_range(port: &AxiPort, id_width: &str) -> String {
    let width = match port.width_rule() {
        AxiWidth::Fixed(1) => return String::new(),
        AxiWidth::Fixed(width) => width.to_string(),
        AxiWidth::Address => "ADDR_WIDTH".to_owned(),
        AxiWidth::Data => "DATA_WIDTH".to_owned(),
        AxiWidth::Id => id_width.to_owned(),
        AxiWidth::Strobe => "DATA_WIDTH/8".to_owned(),
    };
    format!(" [{width}-1:0]")
}

/// Instance zero occupies the least-significant field of a packed vector.
fn indexed_list(prefix: &str, count: u32, suffix: &str) -> String {
    (0..count)
        .rev()
        .map(|idx| format!("{prefix}{idx:02}{suffix}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn concat_ports(prefix: &str, count: u32, suffix: &str) -> String {
    let names = indexed_list(prefix, count, suffix);
    if count == 1 {
        names
    } else {
        format!("{{{names}}}")
    }
}

pub(crate) fn add_crossbar_slave_id_padding(
    modules: &mut ModuleTable<'_>,
    task_name: &str,
    mmap_bindings: &children::ChildMmapBindings<'_>,
) {
    let Some(mm) = modules.get_mut(task_name) else {
        return;
    };
    for (parent, binding) in mmap_bindings.iter() {
        let &children::ChildMmapBinding::Crossbar {
            slave_index,
            wire_id_width: target_width,
            child_id_width: child_width,
        } = binding
        else {
            continue;
        };
        if child_width >= target_width {
            continue;
        }
        let wire_prefix = crossbar_slave_prefix(parent, slave_index);
        for port in m_axi_compact_ports()
            .filter(|p| p.direction == PortDir::Output && matches!(p.width_rule(), AxiWidth::Id))
        {
            let wire_name = format!("{wire_prefix}{}", port.suffix);
            mm.add_assign(ContinuousAssign::new(
                Expr::range(
                    Expr::ident(wire_name),
                    Expr::int(u64::from(target_width - 1)),
                    Expr::int(u64::from(child_width)),
                ),
                Expr::int_const(target_width - child_width, 0),
            ));
        }
    }
}

/// Drive the optional address-channel outputs of the M-AXI port `name`
/// with the values a Vitis HLS `m_axi` adapter drives on a channel it uses.
/// The compact interface a task's children connect leaves them out, so this
/// is the one place every path to memory gets them.
fn tie_optional_address_ports(module: &mut MutableModule, name: &str) {
    let prefix = format!("{M_AXI_PREFIX}{}", sanitize_array_name(name));
    for (stem, value) in OPTIONAL_AXI_ADDRESS_PORTS {
        module.add_assign(ContinuousAssign::new(
            Expr::ident(format!("{prefix}_{}", stem.to_ascii_uppercase())),
            Expr::lit(value),
        ));
    }
}

/// Add M-AXI ports, crossbar instances, and emit crossbar aux files.
///
/// The connections were validated when the stage inputs were prepared.
pub(crate) fn add_m_axi_and_crossbars(
    modules: &mut ModuleTable<'_>,
    outputs: &mut OutputSet<'_>,
    task_name: &str,
    mmap_conns: &std::collections::BTreeMap<String, crate::rtl_state::MMapConnection>,
) {
    for conn in mmap_conns.values() {
        let crossbar = needs_crossbar(conn);
        if let Some(mm) = modules.get_mut(task_name) {
            let id_width = conn.id_width();
            for (_, port) in master_ports(conn) {
                add_m_axi_ports_with_id_width(
                    mm,
                    &port,
                    conn.geometry.data_width(),
                    AXI_ADDR_WIDTH,
                    id_width,
                );
                tie_optional_address_ports(mm, &port);
            }
            if crossbar {
                wire_crossbar(mm, conn);
                mm.add_instance(build_crossbar_instance(conn));
            }
        }
        if crossbar {
            let file_name = format!("{}.v", crossbar_module_name(conn));
            outputs.insert_generated(file_name, generate_crossbar_rtl(conn));
        }
    }
}

fn wire_crossbar(module: &mut MutableModule, conn: &MMapConnection) {
    // The crossbar routes a zero-based hmap address. Add the channel's
    // physical offset to the bits within its region.
    if let Some(addr_width) = conn.geometry.channel_addr_width() {
        for (_, name) in master_ports(conn) {
            for port in
                m_axi_compact_ports().filter(|p| matches!(p.width_rule(), AxiWidth::Address))
            {
                let suffix = port.suffix;
                let raw = crossbar_master_addr_raw(&name, suffix);
                let _ = module.add_signal(width_wire(&raw, AXI_ADDR_WIDTH));
                let local = if addr_width >= AXI_ADDR_WIDTH {
                    Expr::ident(raw)
                } else {
                    Expr::range(
                        Expr::ident(raw),
                        Expr::int(u64::from(addr_width - 1)),
                        Expr::int(0),
                    )
                };
                module.add_assign(ContinuousAssign::new(
                    Expr::ident(format!("{M_AXI_PREFIX}{name}{suffix}")),
                    Expr::plus(Expr::ident(format!("{name}_offset")), local),
                ));
            }
        }
    }
    let id_width = conn.slave_id_width();
    for slave_idx in 0..conn.slaves.len() {
        let prefix = crossbar_slave_prefix(&conn.arg_name, slave_idx);
        for (suffix, width) in compact_widths(conn.geometry.data_width(), id_width) {
            let _ = module.add_signal(width_wire(&format!("{prefix}{suffix}"), width));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::MMapSlave;

    fn slave_w(task: &str, inst_idx: u32, port: &str, threads: u32, id_width: u32) -> MMapSlave {
        MMapSlave {
            task: task.into(),
            inst_idx,
            port: port.into(),
            channel: None,
            threads,
            id_width,
        }
    }

    fn slave(task: &str, inst_idx: u32, port: &str, threads: u32) -> MMapSlave {
        MMapSlave {
            task: task.into(),
            inst_idx,
            port: port.into(),
            channel: None,
            threads,
            id_width: 1,
        }
    }

    #[test]
    fn crossbar_needed_for_multiple_threads() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1), slave("task_b", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        assert!(needs_crossbar(&conn));
    }

    #[test]
    fn no_crossbar_for_single_thread() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        assert!(!needs_crossbar(&conn));
    }

    #[test]
    fn crossbar_needed_for_single_channel_hmap() {
        // chan_count = Some(1) is still an hmap and needs the crossbar
        // (a plain mmap has chan_count = None).
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, Some(1), Some(1024)).unwrap(),
        };
        assert!(needs_crossbar(&conn));
    }

    #[test]
    fn crossbar_params_use_nested_slave_threads() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave_w("leaf", 0, "d", 1, 2), slave("mid", 0, "data", 2)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        let params = build_crossbar_params(&conn);
        let rendered: Vec<String> = params.iter().map(|p| format!("{p}")).collect();
        assert!(
            rendered.iter().any(|p| p.contains("S00_THREADS(1)")),
            "got: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|p| p.contains("S01_THREADS(2)")),
            "got: {rendered:?}"
        );
    }

    #[test]
    fn crossbar_needed_for_hmap_channels() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1), slave("task_a", 1, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, Some(2), Some(1024)).unwrap(),
        };
        assert!(needs_crossbar(&conn));
    }

    #[test]
    fn crossbar_params_structure() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1), slave("task_b", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(64, None, None).unwrap(),
        };
        let params = build_crossbar_params(&conn);
        assert!(
            params.len() >= 4,
            "should have at least DATA/ADDR/S_ID/M_ID"
        );
        assert_eq!(params[0].param_name, "DATA_WIDTH");
    }

    #[test]
    fn crossbar_params_expand_master_id_width_for_slave_routing() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![
                slave("task_a", 0, "data", 1),
                slave("task_b", 0, "data", 1),
                slave("task_c", 0, "data", 1),
            ],
            geometry: tapa_ir::MemoryGeometry::new(64, None, None).unwrap(),
        };
        let text = build_crossbar_instance(&conn).to_string();
        assert!(text.contains(".S_ID_WIDTH(1)"), "got:\n{text}");
        assert!(text.contains(".M_ID_WIDTH(3)"), "got:\n{text}");
    }

    #[test]
    fn crossbar_module_name_format() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![
                slave_w("a", 0, "d", 1, 0),
                slave("b", 0, "d", 1),
                slave("c", 0, "d", 1),
            ],
            geometry: tapa_ir::MemoryGeometry::new(32, Some(2), Some(1024)).unwrap(),
        };
        assert_eq!(crossbar_module_name(&conn), "axi_crossbar_3x2");
    }

    #[test]
    fn compact_widths_follow_axi_subports() {
        let widths =
            compact_widths(512, AXI_ID_WIDTH).collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(widths["_ARADDR"], 64);
        assert_eq!(widths["_AWADDR"], 64);
        assert_eq!(widths["_WDATA"], 512);
        assert_eq!(widths["_WSTRB"], 64);
        assert_eq!(widths["_RID"], 1);
    }

    #[test]
    fn crossbar_slave_suffix_width_only_widens_id_ports() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![
                slave_w("task_a", 0, "data", 1, 2),
                slave("task_b", 0, "data", 1),
            ],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };

        let widths = compact_widths(conn.geometry.data_width(), conn.slave_id_width())
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(widths["_ARID"], 2);
        assert_eq!(widths["_ARVALID"], 1);
        assert_eq!(widths["_AWVALID"], 1);
        assert_eq!(widths["_WDATA"], 32);
    }

    #[test]
    fn add_m_axi_ports_sanitizes_indexed_names() {
        let module = tapa_rtl::VerilogModule::parse("module top(); endmodule").unwrap();
        let mut module = MutableModule::from_parsed(module);
        add_m_axi_ports(&mut module, "chan[0]", 512, 64);
        let text = module.emit().unwrap();
        assert!(text.contains("m_axi_chan_0_ARADDR"), "got:\n{text}");
        assert!(!text.contains("m_axi_chan[0]"), "got:\n{text}");
    }

    #[test]
    fn add_m_axi_ports_uses_explicit_id_width() {
        let module = tapa_rtl::VerilogModule::parse("module top(); endmodule").unwrap();
        let mut module = MutableModule::from_parsed(module);
        add_m_axi_ports_with_id_width(&mut module, "mem", 512, 64, 2);
        let text = module.emit().unwrap();
        assert!(text.contains("m_axi_mem_ARID"), "got:\n{text}");
        assert!(text.contains("[1:0] m_axi_mem_ARID"), "got:\n{text}");
    }

    #[test]
    fn add_m_axi_ports_uses_stable_channel_order() {
        let module = tapa_rtl::VerilogModule::parse("module top(); endmodule").unwrap();
        let mut module = MutableModule::from_parsed(module);
        add_m_axi_ports(&mut module, "mem", 32, 64);
        let text = module.emit().unwrap();

        let ar = text.find("m_axi_mem_ARADDR").unwrap();
        let aw = text.find("m_axi_mem_AWADDR").unwrap();
        let b = text.find("m_axi_mem_BID").unwrap();
        let r = text.find("m_axi_mem_RDATA").unwrap();
        let w = text.find("m_axi_mem_WDATA").unwrap();
        assert!(
            ar < aw && aw < b && b < r && r < w,
            "M-AXI ports must be emitted deterministically by channel:\n{text}"
        );
    }

    #[test]
    fn crossbar_instance_sanitizes_indexed_names() {
        let conn = MMapConnection {
            arg_name: "chan[0]".into(),
            slaves: vec![slave("task_a", 0, "mem", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        let text = build_crossbar_instance(&conn).to_string();
        assert!(text.contains("axi_crossbar__chan_0"), "got:\n{text}");
        assert!(text.contains("m_axi_chan_0_ARADDR"), "got:\n{text}");
        assert!(!text.contains("chan[0]"), "got:\n{text}");
    }

    #[test]
    fn crossbar_instance_connects_multiple_parent_channels() {
        let conn = MMapConnection {
            arg_name: "mat_a".into(),
            slaves: vec![slave("task_a", 0, "mem", 1), slave("task_a", 1, "mem", 1)],
            geometry: tapa_ir::MemoryGeometry::new(512, Some(2), Some(1024)).unwrap(),
        };
        let text = build_crossbar_instance(&conn).to_string();
        assert!(
            text.contains(".m00_ARADDR(m_axi_mat_a_0_ARADDR_raw)"),
            "got:\n{text}"
        );
        assert!(
            text.contains(".m01_ARADDR(m_axi_mat_a_1_ARADDR_raw)"),
            "got:\n{text}"
        );
        assert!(text.contains(".M01_BASE_ADDR(64'd65536)"), "got:\n{text}");
        assert!(
            text.contains(".s00_ARADDR(m_axi_mat_a_s0_ARADDR)"),
            "got:\n{text}"
        );
    }

    #[test]
    fn validate_rejects_zero_slave_threads() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 0)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        let err = validate_mmap_connection(&conn).expect_err("thread count must be nonzero");
        assert!(err.to_string().contains("thread count is 0"), "got: {err}");
    }

    #[test]
    fn validate_rejects_empty_crossbar_downstream() {
        // An hmap port with no downstream child connections.
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![],
            geometry: tapa_ir::MemoryGeometry::new(32, Some(1), Some(1024)).unwrap(),
        };
        let err = validate_mmap_connection(&conn).unwrap_err();
        assert!(
            err.to_string().contains("no downstream connections"),
            "{err}"
        );
    }

    #[test]
    fn crossbar_rtl_generation() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1), slave("task_b", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, None, None).unwrap(),
        };
        let rtl = generate_crossbar_rtl(&conn);
        assert!(rtl.contains("module axi_crossbar_2x1"), "got:\n{rtl}");
        assert!(rtl.contains("axi_crossbar #("), "got:\n{rtl}");
        assert!(rtl.contains("parameter M00_ADDR_WIDTH"), "got:\n{rtl}");
        assert!(
            rtl.contains(".s_axi_araddr({s01_ARADDR, s00_ARADDR})"),
            "got:\n{rtl}"
        );
        assert!(rtl.contains(".m_axi_araddr(m00_ARADDR)"), "got:\n{rtl}");
        assert!(rtl.contains("endmodule"), "got:\n{rtl}");
    }

    #[test]
    fn crossbar_rtl_exposes_multi_channel_base_addresses() {
        let conn = MMapConnection {
            arg_name: "mem".into(),
            slaves: vec![slave("task_a", 0, "data", 1), slave("task_b", 0, "data", 1)],
            geometry: tapa_ir::MemoryGeometry::new(32, Some(2), Some(1024)).unwrap(),
        };
        let rtl = generate_crossbar_rtl(&conn);
        assert!(rtl.contains("parameter M01_BASE_ADDR = 0,"), "got:\n{rtl}");
        assert!(
            rtl.contains(".M_BASE_ADDR({M01_BASE_ADDR, M00_BASE_ADDR})"),
            "got:\n{rtl}"
        );
        assert!(
            rtl.contains(".m_axi_araddr({m01_ARADDR, m00_ARADDR})"),
            "got:\n{rtl}"
        );
    }
}
