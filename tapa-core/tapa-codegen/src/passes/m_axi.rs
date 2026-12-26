//! M-AXI port generation and parameterized AXI crossbar emission.

use std::collections::BTreeMap;
use std::fmt;

use super::{ModulePorts, WirePrefixes};
use tapa_ir::port::rtl_array_name;
use tapa_ir::AxiChannel;
use tapa_protocol::{
    m_axi_compact_ports, m_axi_ports, AxiChannelInfo, AxiPort, AxiWidth, PortDir, AXI_ADDR_WIDTH,
    HANDSHAKE_CLK, HANDSHAKE_RST, M_AXI_MAX_OUTSTANDING, M_AXI_PREFIX,
};
use tapa_rtl::builder::{ContinuousAssign, Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::port::{Port, Width};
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
    format!("{M_AXI_PREFIX}{}", rtl_array_name(name))
}

const RAW_ADDRESS_SUFFIX: &str = "_raw";
const PRIVATE_SUFFIX: &str = "_tapa";

impl WirePrefixes {
    // Indexed masters end in `_<index>`, never `_s<index>` or `_ring`.
    pub(super) fn reserve_master(&mut self, name: &str) {
        if name.contains("_s") || name.ends_with("_ring") {
            self.reserved_axi.insert(wire_prefix(name));
        }
    }

    // A raw address or bridge instance can move independently. For a
    // compact pin, reserve its entire bus so all related names move.
    pub(super) fn reserve_axi(&mut self, name: &str) {
        let slave = name.contains("_s");
        if !slave && !name.ends_with(RAW_ADDRESS_SUFFIX) && !name.ends_with(PRIVATE_SUFFIX) {
            return;
        }
        let stem = name.trim_end_matches(PRIVATE_SUFFIX);
        let claim = if stem.ends_with("__m_axi") || stem.ends_with(RAW_ADDRESS_SUFFIX) {
            Some(name)
        } else if slave && name.starts_with(M_AXI_PREFIX) {
            tapa_protocol::m_axi_compact_suffixes().find_map(|s| name.strip_suffix(s))
        } else {
            None
        };
        self.reserved_axi.extend(claim.map(str::to_owned));
    }

    pub(super) fn private_axi(&self, mut name: String) -> String {
        while self.reserved_axi.contains(&name) {
            name.push_str(PRIVATE_SUFFIX);
        }
        name
    }

    pub(super) fn slave(&self, arg: &str, idx: usize) -> String {
        self.private_axi(format!("{M_AXI_PREFIX}{}_s{idx}", rtl_array_name(arg)))
    }

    /// Resolve each bus once for master, crossbar and child wiring. The catalog
    /// and connection keys retain logical argument names.
    pub(super) fn lower_masters(
        &mut self,
        connections: &mut BTreeMap<String, MMapConnection>,
        source: &ModulePorts<'_>,
    ) {
        for conn in connections.values_mut() {
            let bus = source.controls.memory(&conn.arg_name);
            if bus != conn.arg_name {
                conn.arg_name = bus.into_owned();
            }
            // A sparse graph can infer this public master from the child
            // even when neither the signature nor the shell declares it.
            if !conn.geometry.is_hmap() {
                self.reserve_master(&conn.arg_name);
            }
        }
    }
}

/// A plain mmap has one unindexed master. Hmaps index every channel,
/// including the single-channel case.
fn master_ports(conn: &MMapConnection) -> impl Iterator<Item = String> + '_ {
    (0..conn.channel_count()).map(|idx| {
        let channel = conn.geometry.is_hmap().then_some(idx);
        child_memory_interface(None, &conn.arg_name, channel)
    })
}

/// The start of this region in the parent's zero-based address space.
/// A plain mmap uses one region covering the entire address bus.
pub(super) fn channel_base(channel: u32, addr_width: u32) -> Expr {
    let base = u64::from(channel).checked_shl(addr_width).unwrap_or(0);
    Expr::lit(format!("{AXI_ADDR_WIDTH}'d{base}"))
}

/// Field zero occupies the least-significant bits of every crossbar vector.
fn packed(mut fields: Vec<Expr>) -> Expr {
    fields.reverse();
    super::concat_or_scalar(fields)
}

fn replicate(count: impl fmt::Display, value: impl fmt::Display) -> Expr {
    Expr::lit(format!("{{{count}{{{value}}}}}"))
}

/// The core consumes 32-bit counts and full-width base addresses.
fn crossbar_parameters(conn: &MMapConnection) -> Vec<ParamArg> {
    let (slaves, channels) = (conn.slave_count(), conn.channel_count());
    let width = conn.geometry.channel_addr_width().unwrap_or(AXI_ADDR_WIDTH);
    let threads = conn
        .slaves()
        .map(|(s, _)| Expr::int_const(u32::BITS, s.threads.into()))
        .collect();
    let bases = (0..channels).map(|i| channel_base(i, width)).collect();
    let connect = replicate(conn.connect_bits(), "1'b1");
    let outstanding = format_args!("32'd{M_AXI_MAX_OUTSTANDING}");
    vec![
        ParamArg::int("S_COUNT", slaves),
        ParamArg::int("M_COUNT", channels),
        ParamArg::int("DATA_WIDTH", conn.bus_width),
        ParamArg::int("ADDR_WIDTH", AXI_ADDR_WIDTH),
        ParamArg::int("S_ID_WIDTH", conn.slave_id_width()),
        ParamArg::int("M_ID_WIDTH", conn.id_width()),
        ParamArg::new("S_THREADS", packed(threads)),
        ParamArg::new("S_ACCEPT", replicate(slaves, outstanding)),
        ParamArg::int("M_REGIONS", 1u32),
        ParamArg::new("M_BASE_ADDR", packed(bases)),
        ParamArg::new(
            "M_ADDR_WIDTH",
            replicate(channels, format_args!("32'd{width}")),
        ),
        ParamArg::new("M_CONNECT_READ", connect.clone()),
        ParamArg::new("M_CONNECT_WRITE", connect),
        ParamArg::new("M_ISSUE", replicate(channels, outstanding)),
    ]
}

/// An hmap decodes zero-based addresses. Offset each address within
/// its region before driving the external port.
fn master_signal(
    module: &mut Declarations<'_>,
    name: &str,
    port: &AxiPort,
    region_width: Option<u32>,
    controls: Option<&ModulePorts<'_>>,
    wires: &WirePrefixes,
) -> Result<String, BuilderError> {
    let signal = format!("{M_AXI_PREFIX}{name}{}", port.suffix);
    let (AxiWidth::Address, Some(width)) = (port.width_rule(), region_width) else {
        return Ok(signal);
    };
    let raw = wires.private_axi(format!("{signal}{RAW_ADDRESS_SUFFIX}"));
    super::add_wire(module, &raw, AXI_ADDR_WIDTH)?;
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

/// The core groups signals by AXI field, with one field per interface.
fn add_crossbar(
    module: &mut Declarations<'_>,
    conn: &MMapConnection,
    masters: &[String],
    controls: Option<&ModulePorts<'_>>,
    wires: &WirePrefixes,
) -> Result<(), BuilderError> {
    let name = format!("axi_crossbar__{}", rtl_array_name(&conn.arg_name));
    let mut core = ModuleInstance::new("axi_crossbar", name).with_params(crossbar_parameters(conn));
    core.ports.extend([
        PortArg::signal("clk", HANDSHAKE_CLK),
        PortArg::signal("rst", HANDSHAKE_RST),
    ]);
    let width = conn.geometry.channel_addr_width();
    crossbar_side(&mut core, masters, true, |name, port| {
        master_signal(module, name, port, width, controls, wires)
    })?;
    let slaves = conn
        .slaves()
        .enumerate()
        .map(|(i, _)| wires.slave(&conn.arg_name, i))
        .collect::<Vec<_>>();
    crossbar_side(&mut core, &slaves, false, |prefix, port| {
        let wire = format!("{prefix}{}", port.suffix);
        module.require_wire(
            &wire,
            port.width(conn.bus_width, AXI_ADDR_WIDTH, conn.slave_id_width()),
        )?;
        Ok(wire)
    })?;
    module.add_instance(core);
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

fn crossbar_side(
    core: &mut ModuleInstance,
    names: &[String],
    master: bool,
    mut signal: impl FnMut(&str, &AxiPort) -> Result<String, BuilderError>,
) -> Result<(), BuilderError> {
    let side = if master { "m" } else { "s" };
    let count = names.len();
    let args = &mut core.ports;
    for (name, value) in OPTIONAL_AXI_ADDRESS_PORTS {
        let tie = if master {
            Expr::lit("")
        } else {
            replicate(count, value)
        };
        args.push(PortArg::new(format!("{side}_axi_{name}"), tie));
    }
    for port in m_axi_compact_ports() {
        let mut fields = Vec::with_capacity(count);
        for name in names {
            fields.push(Expr::ident(signal(name, port)?));
        }
        let mut pin = format!("{side}_axi{}", port.suffix);
        pin.make_ascii_lowercase();
        args.push(PortArg::new(pin, packed(fields)));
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
    Ok(())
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

/// Add each parent port and connect shared memories to the crossbar core.
pub(super) fn add_m_axi_and_crossbars(
    module: &mut Declarations<'_>,
    mmap_conns: &BTreeMap<String, MMapConnection>,
    controls: Option<&ModulePorts<'_>>,
    wires: &WirePrefixes,
) -> Result<(), BuilderError> {
    for conn in mmap_conns.values() {
        let masters = master_ports(conn).collect::<Vec<_>>();
        for port in &masters {
            for pin in build_m_axi_ports(port, conn.bus_width, AXI_ADDR_WIDTH, conn.id_width()) {
                module.require_port(pin)?;
            }
            tie_optional_address_ports(module, port);
        }
        if conn.needs_crossbar() {
            add_crossbar(module, conn, &masters, controls, wires)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::MMapSlave;
    use tapa_protocol::AXI_ID_WIDTH;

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

    fn check_crossbar(conn: &MMapConnection, expected: &[&str]) -> String {
        let mut module = empty_module();
        let masters = master_ports(conn).collect::<Vec<_>>();
        let reserved = WirePrefixes::default();
        add_crossbar(&mut module.declarations(), conn, &masters, None, &reserved).unwrap();
        let text = module.emit().unwrap();
        for field in expected {
            assert!(text.contains(field), "{field} missing from {text}");
        }
        text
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
        check_crossbar(&conn, &[".S_THREADS({32'd2, 32'd1})"]);
    }

    #[test]
    fn crossbar_needed_for_hmap_channels() {
        let conn = connection("mem", 32, Some(2), &[(1, 1), (1, 1)]).unwrap();
        assert!(conn.needs_crossbar());
    }

    #[test]
    fn crossbar_params_structure() {
        let conn = connection("mem", 64, None, &[(1, 1), (1, 1)]).unwrap();
        check_crossbar(
            &conn,
            &[
                ".DATA_WIDTH(64)",
                ".ADDR_WIDTH(64)",
                ".S_ACCEPT({2{32'd16}})",
                ".M_ISSUE({1{32'd16}})",
            ],
        );
    }

    #[test]
    fn crossbar_params_expand_master_id_width_for_slave_routing() {
        let conn = connection("mem", 64, None, &[(1, 1), (1, 1), (1, 1)]).unwrap();
        check_crossbar(&conn, &[".S_ID_WIDTH(1)", ".M_ID_WIDTH(3)"]);
    }

    #[test]
    fn crossbar_core_receives_both_dimensions() {
        let conn = connection("mem", 32, Some(2), &[(1, 0), (1, 1), (1, 1)]).unwrap();
        check_crossbar(
            &conn,
            &[
                ".S_COUNT(3)",
                ".M_COUNT(2)",
                ".M_CONNECT_READ({6{1'b1}})",
                ".M_CONNECT_WRITE({6{1'b1}})",
            ],
        );
    }

    #[test]
    fn compact_widths_follow_axi_subports() {
        let conn = connection("mem", 512, None, &[(1, 1), (1, 1)]).unwrap();
        check_crossbar(
            &conn,
            &[
                "wire [63:0] m_axi_mem_s0_ARADDR;",
                "wire [63:0] m_axi_mem_s0_AWADDR;",
                "wire [511:0] m_axi_mem_s0_WDATA;",
                "wire [63:0] m_axi_mem_s0_WSTRB;",
                "wire m_axi_mem_s0_RID;",
            ],
        );
    }

    #[test]
    fn crossbar_slave_suffix_width_only_widens_id_ports() {
        let conn = connection("mem", 32, None, &[(1, 2), (1, 1)]).unwrap();
        check_crossbar(
            &conn,
            &[
                "wire [1:0] m_axi_mem_s1_ARID;",
                "wire m_axi_mem_s1_ARVALID;",
                "wire m_axi_mem_s1_AWVALID;",
                "wire [31:0] m_axi_mem_s1_WDATA;",
            ],
        );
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
        let text = check_crossbar(&conn, &["axi_crossbar__chan_0", "m_axi_chan_0_ARADDR"]);
        assert!(!text.contains("chan[0]"), "got:\n{text}");
    }

    #[test]
    fn crossbar_instance_connects_multiple_parent_channels() {
        let conn = connection("mat_a", 512, Some(2), &[(1, 1), (1, 1)]).unwrap();
        check_crossbar(
            &conn,
            &[
                ".m_axi_araddr({m_axi_mat_a_1_ARADDR_raw, m_axi_mat_a_0_ARADDR_raw})",
                ".M_BASE_ADDR({64'd65536, 64'd0})",
                ".s_axi_araddr({m_axi_mat_a_s1_ARADDR, m_axi_mat_a_s0_ARADDR})",
            ],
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
        let rtl = check_crossbar(
            &conn,
            &[
                "axi_crossbar #(",
                ".M_ADDR_WIDTH({1{32'd64}})",
                ".s_axi_araddr({m_axi_mem_s1_ARADDR, m_axi_mem_s0_ARADDR})",
                ".m_axi_araddr(m_axi_mem_ARADDR)",
            ],
        );
        let other = connection("other", 128, None, &[(2, 3), (1, 2)]).unwrap();
        assert_ne!(crossbar_parameters(&conn), crossbar_parameters(&other));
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
        check_crossbar(
            &conn,
            &[
                ".M_ADDR_WIDTH({2{32'd12}})",
                ".M_BASE_ADDR({64'd4096, 64'd0})",
                ".m_axi_araddr({m_axi_mem_1_ARADDR_raw, m_axi_mem_0_ARADDR_raw})",
            ],
        );
    }
}
