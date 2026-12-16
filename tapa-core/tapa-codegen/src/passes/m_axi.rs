//! M-AXI port generation and parameterized AXI crossbar emission.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use super::ModulePorts;
use tapa_ir::AxiChannel;
use tapa_protocol::{
    m_axi_compact_ports, m_axi_compact_suffixes, m_axi_ports, AxiChannelInfo, AxiPort, AxiWidth,
    PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK, HANDSHAKE_RST, M_AXI_MAX_OUTSTANDING,
    M_AXI_PREFIX,
};
use tapa_rtl::builder::{ContinuousAssign, Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::{BuilderError, VerilogModule};

use super::{child_memory_interface, OPTIONAL_AXI_ADDRESS_PORTS};
use crate::error::CodegenError;
use crate::rtl_state::MMapConnection;

/// One slot per compact protocol pin, in emission order, including
/// missing declarations. A longer bundle name cannot fill a shorter one's slot.
pub(crate) fn declared_axi<'m, 'a>(
    module: &'m crate::state::ModulePorts<'a>,
    prefix: &str,
) -> impl Iterator<Item = (&'static AxiPort, Option<&'a Port>)> + 'm {
    let mut name = prefix.to_owned();
    let len = prefix.len();
    m_axi_compact_ports().map(move |entry| {
        name.truncate(len);
        name.push_str(entry.suffix);
        (entry, module.bus_pin(&name))
    })
}

/// Merge one RDATA or WDATA declaration into its physical bus width.
/// Opaque bounds cannot override a known width in the other direction.
pub fn merge_data_width(
    width: &mut Option<u32>,
    module: &VerilogModule,
    pin: &Port,
) -> Result<(), String> {
    if let Some(bits) = pin.bit_width_with_parameters(&module.parameters) {
        let expected = width.get_or_insert(bits);
        if *expected != bits {
            return Err(format!("{} is {bits} bits, expected {expected}", pin.name));
        }
    }
    Ok(())
}

/// Add the M-AXI ports in protocol order, retaining compatible HLS declarations.
pub fn add_m_axi_ports_with_id_width(
    module: &mut MutableModule,
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) -> Result<(), BuilderError> {
    build_m_axi_ports(name, data_width, addr_width, id_width)
        .try_for_each(|port| module.require_port(port))
}

/// The ordered AXI declarations shared by generated fabric and custom RTL shells.
pub(crate) fn build_m_axi_ports(
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) -> impl Iterator<Item = Port> {
    let prefix = wire_prefix(name);
    m_axi_ports().map(move |entry| {
        Port::new(
            format!("{prefix}{}", entry.suffix),
            entry.direction.into(),
            Width::bits(entry.width(data_width, addr_width, id_width)),
        )
    })
}

/// Build crossbar module name: `axi_crossbar_{slaves}x{channels}`.
fn crossbar_module_name(conn: &MMapConnection) -> String {
    let (slaves, channels) = (conn.slave_count(), conn.channel_count());
    format!("axi_crossbar_{slaves}x{channels}")
}

/// Translate the IR's channel name to the RTL protocol vocabulary.
pub(crate) const fn channel_info(channel: AxiChannel) -> &'static AxiChannelInfo {
    match channel {
        AxiChannel::ReadAddress => &tapa_protocol::AXI_AR,
        AxiChannel::ReadData => &tapa_protocol::AXI_R,
        AxiChannel::WriteAddress => &tapa_protocol::AXI_AW,
        AxiChannel::WriteData => &tapa_protocol::AXI_W,
        AxiChannel::WriteResponse => &tapa_protocol::AXI_B,
    }
}

pub(crate) fn wire_prefix(name: &str) -> String {
    format!("{M_AXI_PREFIX}{}", sanitize_array_name(name))
}

/// Internal wire prefix for a crossbar slave-side child connection.
pub(super) fn crossbar_slave_prefix(arg_name: &str, slave_idx: usize) -> String {
    format!("{}_s{slave_idx}", wire_prefix(arg_name))
}

/// A plain mmap has one unindexed master. Hmaps index every channel,
/// including the single-channel case.
fn master_ports(conn: &MMapConnection) -> impl Iterator<Item = (u32, String)> + '_ {
    (0..conn.channel_count()).map(|idx| {
        let channel = conn.geometry.is_hmap().then_some(idx);
        (idx, child_memory_interface(&conn.arg_name, channel))
    })
}

/// The start of this region in the parent's zero-based address space.
/// A plain mmap uses one region covering the entire address bus.
pub(super) fn channel_base(channel: u32, addr_width: u32) -> Expr {
    let base = u64::from(channel).checked_shl(addr_width).unwrap_or(0);
    Expr::lit(format!("{AXI_ADDR_WIDTH}'d{base}"))
}

/// The reusable wrapper declares each parameter with a shape-only default.
/// Each parent supplies its own bus geometry and nested thread counts.
fn crossbar_parameters(conn: &MMapConnection) -> (String, Vec<ParamArg>) {
    let mut defaults = String::new();
    let mut params = Vec::new();
    let mut declare = |param: ParamArg, default: &dyn fmt::Display| {
        let comma = if params.is_empty() { "" } else { "," };
        let name = &param.param_name;
        let _ = write!(defaults, "{comma}\n  parameter {name} = {default}");
        params.push(param);
    };
    declare(ParamArg::int("DATA_WIDTH", conn.bus_width), &32);
    declare(ParamArg::int("ADDR_WIDTH", AXI_ADDR_WIDTH), &AXI_ADDR_WIDTH);
    declare(
        ParamArg::int("S_ID_WIDTH", conn.slave_id_width()),
        &AXI_ID_WIDTH,
    );
    declare(
        ParamArg::int("M_ID_WIDTH", conn.id_width()),
        &format_args!("S_ID_WIDTH+$clog2({})", conn.slave_count()),
    );

    let width = conn.geometry.channel_addr_width().unwrap_or(AXI_ADDR_WIDTH);
    for idx in 0..conn.channel_count() {
        declare(
            ParamArg::new(format!("M{idx:02}_BASE_ADDR"), channel_base(idx, width)),
            &0,
        );
        declare(
            ParamArg::int(format!("M{idx:02}_ADDR_WIDTH"), width),
            &"ADDR_WIDTH",
        );
        declare(
            ParamArg::int(format!("M{idx:02}_ISSUE"), M_AXI_MAX_OUTSTANDING),
            &M_AXI_MAX_OUTSTANDING,
        );
    }
    for (idx, (slave, _)) in conn.slaves().enumerate() {
        let threads = Expr::int_const(u32::BITS, u64::from(slave.threads));
        declare(
            ParamArg::new(format!("S{idx:02}_THREADS"), threads),
            &"32'd1",
        );
    }
    (defaults, params)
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

/// An hmap decodes zero-based addresses. Offset each address within
/// its region before driving the external port.
fn master_signal(
    module: &mut Declarations<'_>,
    name: &str,
    port: &AxiPort,
    region_width: Option<u32>,
    controls: Option<&ModulePorts<'_>>,
) -> Result<String, BuilderError> {
    let signal = format!("{M_AXI_PREFIX}{name}{}", port.suffix);
    let (AxiWidth::Address, Some(width)) = (port.width_rule(), region_width) else {
        return Ok(signal);
    };
    let raw = format!("{signal}_raw");
    module.require_wire(&raw, AXI_ADDR_WIDTH)?;
    let wire = Expr::ident(&raw);
    let local = if width < AXI_ADDR_WIDTH {
        Expr::range(wire, Expr::int(u64::from(width - 1)), Expr::int(0))
    } else {
        wire
    };
    module.drive(
        signal,
        Expr::plus(Expr::ident(ModulePorts::offset(controls, name)), local),
    );
    Ok(raw)
}

/// Declare each wire as it is connected to the crossbar instance.
fn add_crossbar(
    module: &mut Declarations<'_>,
    conn: &MMapConnection,
    params: Vec<ParamArg>,
    controls: Option<&ModulePorts<'_>>,
) -> Result<(), BuilderError> {
    let mut ports = vec![
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("rst", HANDSHAKE_RST),
    ];
    let region_width = conn.geometry.channel_addr_width();
    for (idx, name) in master_ports(conn) {
        for port in m_axi_compact_ports() {
            let signal = master_signal(module, &name, port, region_width, controls)?;
            ports.push(PortArg::signal(format!("m{idx:02}{}", port.suffix), signal));
        }
    }
    let id_width = conn.slave_id_width();
    for (idx, _) in conn.slaves().enumerate() {
        let prefix = crossbar_slave_prefix(&conn.arg_name, idx);
        for (suffix, width) in compact_widths(conn.bus_width, id_width) {
            let signal = format!("{prefix}{suffix}");
            module.require_wire(&signal, width)?;
            ports.push(PortArg::signal(format!("s{idx:02}{suffix}"), signal));
        }
    }
    let name = format!("axi_crossbar__{}", sanitize_array_name(&conn.arg_name));
    module.add_instance(
        ModuleInstance::new(crossbar_module_name(conn), name)
            .with_params(params)
            .with_ports(ports),
    );
    Ok(())
}

/// Address bits of the smallest region `axi_crossbar_addr.v` decodes: it
/// rejects an `M_ADDR_WIDTH` below 12, and one of 0 disables the region.
const CROSSBAR_MIN_ADDR_WIDTH: u32 = 12;

pub(crate) fn validate_mmap_connection(conn: &MMapConnection) -> Result<(), CodegenError> {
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

/// Wrapper pins are grouped by interface, core pins by AXI signal.
/// Declare masters first, then connect the core in slave-first order.
fn generate_crossbar_rtl(conn: &MMapConnection, name: &str, defaults: &str) -> String {
    let (slaves, channels) = (conn.slave_count(), conn.channel_count());
    let mut rtl = format!(
        "// Auto-generated AXI crossbar: {slaves} slaves x {channels} channels\n\
         module {name} #({defaults}\n) (\n  input wire clk,\n  input wire rst"
    );
    let master = crossbar_side(&mut rtl, channels, true);
    let slave = crossbar_side(&mut rtl, slaves, false);

    let mut core = ModuleInstance::new("axi_crossbar", "xbar");
    let connect = replicate(conn.connect_bits(), "1'b1");
    let packed = |key| Expr::concat(indexed_fields("M", channels, key));
    core.params.extend([
        ParamArg::int("S_COUNT", slaves),
        ParamArg::int("M_COUNT", channels),
    ]);
    for key in ["DATA_WIDTH", "ADDR_WIDTH", "S_ID_WIDTH", "M_ID_WIDTH"] {
        core.params.push(ParamArg::new(key, Expr::ident(key)));
    }
    core.params.extend([
        ParamArg::new(
            "S_THREADS",
            Expr::concat(indexed_fields("S", slaves, "_THREADS")),
        ),
        ParamArg::new(
            "S_ACCEPT",
            replicate(slaves, format_args!("32'd{M_AXI_MAX_OUTSTANDING}")),
        ),
        ParamArg::int("M_REGIONS", 1u32),
        ParamArg::new("M_BASE_ADDR", packed("_BASE_ADDR")),
        ParamArg::new("M_ADDR_WIDTH", packed("_ADDR_WIDTH")),
        ParamArg::new("M_CONNECT_READ", connect.clone()),
        ParamArg::new("M_CONNECT_WRITE", connect),
        ParamArg::new("M_ISSUE", packed("_ISSUE")),
    ]);

    core.ports.extend(["clk", "rst"].map(super::passthrough));
    core.ports.extend(slave);
    core.ports.extend(master);
    let _ = write!(rtl, "\n);\n\n{core}\nendmodule //{name}");
    rtl
}

fn replicate(count: impl Into<u64>, value: impl fmt::Display) -> Expr {
    Expr::lit(format!("{{{}{{{value}}}}}", count.into()))
}

/// The core drives the master's outputs and the slave's inputs.
fn crossbar_side(rtl: &mut String, count: u32, master: bool) -> Vec<PortArg> {
    let (side, driven, id_width) = if master {
        ("m", PortDir::Output, "M_ID_WIDTH")
    } else {
        ("s", PortDir::Input, "S_ID_WIDTH")
    };
    for idx in 0..count {
        for port in m_axi_compact_ports() {
            let direction = if port.direction == driven {
                Direction::Output
            } else {
                Direction::Input
            };
            let range = fmt::from_fn(|f| match port.width_rule() {
                AxiWidth::Fixed(1) => Ok(()),
                AxiWidth::Fixed(width) => write!(f, " [{width}-1:0]"),
                AxiWidth::Address => f.write_str(" [ADDR_WIDTH-1:0]"),
                AxiWidth::Data => f.write_str(" [DATA_WIDTH-1:0]"),
                AxiWidth::Id => write!(f, " [{id_width}-1:0]"),
                AxiWidth::Strobe => f.write_str(" [DATA_WIDTH/8-1:0]"),
            });
            let _ = write!(
                rtl,
                ",\n  {direction} wire{range} {side}{idx:02}{}",
                port.suffix
            );
        }
    }
    let mut args = Vec::new();
    for (name, value) in OPTIONAL_AXI_ADDRESS_PORTS {
        let tie = if master {
            Expr::lit("")
        } else {
            replicate(count, value)
        };
        args.push(PortArg::new(format!("{side}_axi_{name}"), tie));
    }
    for suffix in m_axi_compact_suffixes() {
        let signal = super::concat_or_scalar(indexed_fields(side, count, suffix));
        args.push(PortArg::new(
            format!("{side}_axi{}", suffix.to_ascii_lowercase()),
            signal,
        ));
    }
    // USER follows the payload. Tie inputs low and leave outputs open.
    for channel in super::async_mmap::fifo_channels() {
        let pin = |suffix| format!("{side}_axi_{}{suffix}", channel.rtl_name());
        let value = if channel.flows_to_memory() == master {
            Expr::lit("")
        } else {
            Expr::lit(format!("{count}'b0"))
        };
        args.push(PortArg::new(pin("user"), value));
        if master && matches!(channel, AxiChannel::WriteAddress | AxiChannel::ReadAddress) {
            args.push(PortArg::new(pin("region"), Expr::lit("")));
        }
    }
    args
}

/// Instance zero occupies the least-significant field of a packed vector.
fn indexed_fields(prefix: &str, count: u32, suffix: &str) -> Vec<Expr> {
    (0..count)
        .rev()
        .map(|idx| Expr::ident(format!("{prefix}{idx:02}{suffix}")))
        .collect()
}

/// Direct ports and FIFO bridges both use the low bits of a wider
/// crossbar ID wire. Non-ID fields always span the full wire.
pub(super) fn slave_signal(prefix: &str, port: &AxiPort, widths: Option<(u32, u32)>) -> Expr {
    let wire = Expr::ident(format!("{prefix}{}", port.suffix));
    match (port.width_rule(), widths) {
        (AxiWidth::Id, Some((target, child))) if child > 0 && child < target => {
            Expr::range(wire, Expr::int(u64::from(child - 1)), Expr::int(0))
        }
        _ => wire,
    }
}

/// Unused high bits of an output ID are driven low on a wider shared bus.
pub(super) fn pad_slave_ids(
    module: &mut Declarations<'_>,
    wire_prefix: &str,
    target_width: u32,
    child_width: u32,
) {
    if child_width >= target_width {
        return;
    }
    for port in m_axi_compact_ports()
        .filter(|p| p.direction == PortDir::Output && matches!(p.width_rule(), AxiWidth::Id))
    {
        let wire_name = format!("{wire_prefix}{}", port.suffix);
        module.add_assign(ContinuousAssign::new(
            Expr::range(
                Expr::ident(wire_name),
                Expr::int(u64::from(target_width - 1)),
                Expr::int(u64::from(child_width)),
            ),
            Expr::int_const(target_width - child_width, 0),
        ));
    }
}

/// Drive the optional address-channel outputs of the M-AXI port `name`
/// with the values a Vitis HLS `m_axi` adapter drives on a channel it uses.
/// The compact interface a task's children connect leaves them out, so this
/// is the one place every path to memory gets them.
fn tie_optional_address_ports(module: &mut Declarations<'_>, name: &str) {
    let prefix = wire_prefix(name);
    for (stem, value) in OPTIONAL_AXI_ADDRESS_PORTS {
        module.drive(
            format!("{prefix}_{}", stem.to_ascii_uppercase()),
            Expr::lit(value),
        );
    }
}

/// Add M-AXI ports, crossbar instances, and emit crossbar aux files.
///
/// The caller has checked each connection's geometry.
pub(crate) fn add_m_axi_and_crossbars(
    mut module: Option<&mut Declarations<'_>>,
    artifacts: &mut crate::ArtifactManifest,
    mmap_conns: &BTreeMap<String, MMapConnection>,
    controls: Option<&ModulePorts<'_>>,
) -> Result<(), CodegenError> {
    for conn in mmap_conns.values() {
        if let Some(mm) = module.as_mut() {
            let id_width = conn.id_width();
            for (_, port) in master_ports(conn) {
                for pin in build_m_axi_ports(&port, conn.bus_width, AXI_ADDR_WIDTH, id_width) {
                    mm.require_port(pin)?;
                }
                tie_optional_address_ports(mm, &port);
            }
        }
        if conn.needs_crossbar() {
            let (defaults, params) = crossbar_parameters(conn);
            if let Some(mm) = module.as_mut() {
                add_crossbar(mm, conn, params, controls)?;
            }
            let shape = (conn.slave_count(), conn.channel_count());
            if artifacts.crossbars.insert(shape) {
                let name = crossbar_module_name(conn);
                artifacts.add_rtl(&name, generate_crossbar_rtl(conn, &name, &defaults))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::MMapSlave;

    fn connection(
        name: &str,
        width: u32,
        channels: Option<u32>,
        threads_and_ids: &[(u32, u32)],
    ) -> Result<MMapConnection, CodegenError> {
        let geometry =
            tapa_ir::MemoryGeometry::new(width, channels, channels.map(|_| 1024)).unwrap();
        let slaves = threads_and_ids
            .iter()
            .enumerate()
            .map(|(inst_idx, &(threads, id_width))| MMapSlave {
                task: "child".into(),
                instance: format!("child_{inst_idx}"),
                category: tapa_ir::ArgCategory::Mmap,
                port: "data".into(),
                channels: None,
                threads,
                id_width,
            })
            .collect();
        MMapConnection::new(name, geometry, width, slaves)
    }

    fn crossbar_text(conn: &MMapConnection) -> String {
        let mut module = empty_module();
        let (_, params) = crossbar_parameters(conn);
        add_crossbar(&mut module.declarations(), conn, params, None).unwrap();
        module.emit().unwrap()
    }

    fn empty_module() -> MutableModule {
        MutableModule::from_parsed(
            tapa_rtl::VerilogModule::parse("module top(); endmodule").unwrap(),
        )
    }

    #[test]
    fn crossbar_needed_for_multiple_threads() {
        let conn = connection("mem", 32, None, &[(1, 1), (1, 1)]).unwrap();
        assert!(conn.needs_crossbar());
    }

    #[test]
    fn no_crossbar_for_single_thread() {
        let conn = connection("mem", 32, None, &[(1, 1)]).unwrap();
        assert!(!conn.needs_crossbar());
    }

    #[test]
    fn crossbar_needed_for_single_channel_hmap() {
        // chan_count = Some(1) is still an hmap and needs the crossbar
        // (a plain mmap has chan_count = None).
        let conn = connection("mem", 32, Some(1), &[(1, 1)]).unwrap();
        assert!(conn.needs_crossbar());
    }

    #[test]
    fn crossbar_params_use_nested_slave_threads() {
        let conn = connection("mem", 32, None, &[(1, 2), (2, 1)]).unwrap();
        let (_, params) = crossbar_parameters(&conn);
        let rendered: Vec<String> = params.iter().map(|p| format!("{p}")).collect();
        assert!(
            rendered.iter().any(|p| p.contains("S00_THREADS(32'd1)")),
            "got: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|p| p.contains("S01_THREADS(32'd2)")),
            "got: {rendered:?}"
        );
    }

    #[test]
    fn crossbar_needed_for_hmap_channels() {
        let conn = connection("mem", 32, Some(2), &[(1, 1), (1, 1)]).unwrap();
        assert!(conn.needs_crossbar());
    }

    #[test]
    fn crossbar_params_structure() {
        let conn = connection("mem", 64, None, &[(1, 1), (1, 1)]).unwrap();
        let (_, params) = crossbar_parameters(&conn);
        assert!(
            params.len() >= 4,
            "should have at least DATA/ADDR/S_ID/M_ID"
        );
        assert_eq!(params[0].param_name, "DATA_WIDTH");
    }

    #[test]
    fn crossbar_params_expand_master_id_width_for_slave_routing() {
        let conn = connection("mem", 64, None, &[(1, 1), (1, 1), (1, 1)]).unwrap();
        let text = crossbar_text(&conn);
        assert!(text.contains(".S_ID_WIDTH(1)"), "got:\n{text}");
        assert!(text.contains(".M_ID_WIDTH(3)"), "got:\n{text}");
    }

    #[test]
    fn crossbar_module_name_format() {
        let conn = connection("mem", 32, Some(2), &[(1, 0), (1, 1), (1, 1)]).unwrap();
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
        let conn = connection("mem", 32, None, &[(1, 2), (1, 1)]).unwrap();

        let widths = compact_widths(conn.bus_width, conn.slave_id_width())
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(widths["_ARID"], 2);
        assert_eq!(widths["_ARVALID"], 1);
        assert_eq!(widths["_AWVALID"], 1);
        assert_eq!(widths["_WDATA"], 32);
    }

    #[test]
    fn add_m_axi_ports_sanitizes_indexed_names() {
        let mut module = empty_module();
        add_m_axi_ports_with_id_width(&mut module, "chan[0]", 512, 64, AXI_ID_WIDTH).unwrap();
        let text = module.emit().unwrap();
        assert!(text.contains("m_axi_chan_0_ARADDR"), "got:\n{text}");
        assert!(!text.contains("m_axi_chan[0]"), "got:\n{text}");
    }

    #[test]
    fn add_m_axi_ports_uses_explicit_id_width() {
        let mut module = empty_module();
        add_m_axi_ports_with_id_width(&mut module, "mem", 512, 64, 2).unwrap();
        let text = module.emit().unwrap();
        assert!(text.contains("m_axi_mem_ARID"), "got:\n{text}");
        assert!(text.contains("[1:0] m_axi_mem_ARID"), "got:\n{text}");
    }

    #[test]
    fn add_m_axi_ports_uses_stable_channel_order() {
        let mut module = empty_module();
        add_m_axi_ports_with_id_width(&mut module, "mem", 32, 64, AXI_ID_WIDTH).unwrap();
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
        let conn = connection("chan[0]", 32, None, &[(1, 1)]).unwrap();
        let text = crossbar_text(&conn);
        assert!(text.contains("axi_crossbar__chan_0"), "got:\n{text}");
        assert!(text.contains("m_axi_chan_0_ARADDR"), "got:\n{text}");
        assert!(!text.contains("chan[0]"), "got:\n{text}");
    }

    #[test]
    fn crossbar_instance_connects_multiple_parent_channels() {
        let conn = connection("mat_a", 512, Some(2), &[(1, 1), (1, 1)]).unwrap();
        let text = crossbar_text(&conn);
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
        let err = connection("mem", 32, None, &[(0, 1)]).expect_err("thread count must be nonzero");
        assert!(err.to_string().contains("thread count is 0"), "got: {err}");
    }

    #[test]
    fn validate_rejects_empty_crossbar_downstream() {
        // An hmap port with no downstream child connections.
        let err = connection("mem", 32, Some(1), &[]).unwrap_err();
        assert!(
            err.to_string().contains("no downstream connections"),
            "{err}"
        );
    }

    #[test]
    fn crossbar_rtl_generation() {
        let conn = connection("mem", 32, None, &[(1, 1), (1, 1)]).unwrap();
        let (defaults, params) = crossbar_parameters(&conn);
        let rtl = generate_crossbar_rtl(&conn, &crossbar_module_name(&conn), &defaults);
        let other = connection("other", 128, None, &[(2, 3), (1, 2)]).unwrap();
        let (defaults, overrides) = crossbar_parameters(&other);
        let shared = generate_crossbar_rtl(&other, &crossbar_module_name(&other), &defaults);
        assert_eq!(rtl, shared, "one wrapper per crossbar shape");
        assert_ne!(params, overrides, "each instance supplies its own geometry");
        assert!(rtl.contains("module axi_crossbar_2x1"), "got:\n{rtl}");
        assert!(rtl.contains("axi_crossbar #("), "got:\n{rtl}");
        assert!(rtl.contains("parameter M00_ADDR_WIDTH"), "got:\n{rtl}");
        assert!(
            rtl.contains(".s_axi_araddr({s01_ARADDR, s00_ARADDR})"),
            "got:\n{rtl}"
        );
        assert!(rtl.contains(".m_axi_araddr(m00_ARADDR)"), "got:\n{rtl}");
        let asset = crate::support_assets::VerilogAssets::get("axi_crossbar.v").unwrap();
        let core = VerilogModule::parse(std::str::from_utf8(&asset.data).unwrap()).unwrap();
        for pin in core.ports {
            let name = pin.name;
            assert_eq!(rtl.matches(&format!(".{name}(")).count(), 1, "{name}");
        }
        assert!(rtl.contains("endmodule"), "got:\n{rtl}");
    }

    #[test]
    fn crossbar_rtl_exposes_multi_channel_base_addresses() {
        let conn = connection("mem", 32, Some(2), &[(1, 1), (1, 1)]).unwrap();
        let (defaults, _) = crossbar_parameters(&conn);
        let rtl = generate_crossbar_rtl(&conn, &crossbar_module_name(&conn), &defaults);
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
