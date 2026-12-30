//! M-AXI port generation and parameterized AXI crossbar emission.

use std::fmt;

use tapa_ir::port::rtl_array_name;
use tapa_ir::AxiChannel;
use tapa_protocol::{
    m_axi_compact_ports, m_axi_ports, AxiPort, AxiWidth, PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH,
    M_AXI_MAX_OUTSTANDING, M_AXI_PREFIX,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::port::{Port, Width};
use tapa_rtl::BuilderError;

use super::{memory_channel, packed, ModulePorts, WireNames};
use crate::error::CodegenError;
use crate::rtl_state::MMapConnection;

/// One bit per compact pin, in the order used for both width checks and wiring.
pub(crate) fn compact_pins() -> impl Iterator<Item = (u64, &'static AxiPort)> {
    (0..).zip(m_axi_compact_ports()).map(|(i, pin)| {
        let bit = 1_u64
            .checked_shl(i)
            .expect("compact AXI catalog fits one word");
        (bit, pin)
    })
}

/// Add the M-AXI ports in protocol order, retaining compatible HLS declarations.
pub fn add_m_axi_ports_with_id_width(
    module: &mut MutableModule,
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) -> Result<(), BuilderError> {
    let mut pins = module.declarations();
    build_m_axi_ports(&rtl_array_name(name), data_width, addr_width, id_width)
        .try_for_each(|port| pins.require_port(port))
}

/// The HLS shell may already provide a bus, but even a type-compatible
/// pin cannot serve as both a scalar input and an AXI signal.
pub(super) fn declare_master(
    module: &mut Declarations<'_>,
    source: &ModulePorts<'_>,
    name: &str,
    data_width: u32,
    id_width: u32,
) -> Result<(), BuilderError> {
    for pin in build_m_axi_ports(name, data_width, AXI_ADDR_WIDTH, id_width) {
        if source.pins.is_scalar(&pin.name) {
            return Err(BuilderError::DuplicatePort(pin.name));
        }
        module.require_port(pin)?;
    }
    Ok(())
}

/// Unused upper memories still have addresses in their caller or host.
/// Preserve a master per address without building a crossbar.
pub(super) fn idle_masters(
    module: &mut Declarations<'_>,
    source: &ModulePorts<'_>,
    port: &tapa_ir::Port,
    control_s_axi: bool,
) -> Result<(), BuilderError> {
    let bus = source.controls.memory(&port.name);
    for channel in crate::rtl_state::child_memory_channels(port.chan_count) {
        let name = memory_channel(&bus, channel);
        // A partial direct shell can omit even a very large unused hmap.
        if !control_s_axi && source.address_pin(&name).is_none() {
            break;
        }
        let width = tapa_ir::port::platform_axi_width(port.width);
        declare_master(module, source, &name, width, AXI_ID_WIDTH)?;
        for pin in m_axi_ports().filter(|pin| pin.direction == PortDir::Output) {
            let value = Expr::lit(pin.tie_off.unwrap_or("0"));
            module.drive(master_pin(&name, pin.suffix), value);
        }
    }
    Ok(())
}

/// The caller supplies a resolved physical interface, including HLS aliases.
pub(crate) fn master_pin(interface: &str, suffix: &str) -> String {
    [M_AXI_PREFIX, interface, suffix].concat()
}

/// Ordered AXI declarations for an already resolved physical bus.
pub(crate) fn build_m_axi_ports(
    name: &str,
    data_width: u32,
    addr_width: u32,
    id_width: u32,
) -> impl Iterator<Item = Port> + '_ {
    m_axi_ports().map(move |entry| {
        Port::new(
            master_pin(name, entry.suffix),
            entry.direction.into(),
            Width::bits(entry.width(data_width, addr_width, id_width)),
        )
    })
}

impl WireNames<'_> {
    pub(super) fn slave(&self, bus: &str, idx: u32) -> String {
        [&self.prefix, "bus_slave_", bus, "_s", &idx.to_string()].concat()
    }
}

/// The start of this region in the parent's zero-based address space.
/// A plain mmap uses one region covering the entire address bus.
pub(super) fn channel_base(channel: u32, addr_width: u32) -> Expr {
    let base = u64::from(channel).checked_shl(addr_width).unwrap_or(0);
    Expr::lit(format!("{AXI_ADDR_WIDTH}'d{base}"))
}

fn replicate(count: impl fmt::Display, value: impl fmt::Display) -> Expr {
    Expr::lit(format!("{{{count}{{{value}}}}}"))
}

/// The core consumes 32-bit counts and full-width base addresses.
fn crossbar_parameters(conn: &MMapConnection) -> Vec<ParamArg> {
    let (slaves, channels) = (conn.slave_count, conn.geometry.channel_count());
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
        ParamArg::int("S_ID_WIDTH", conn.slave_id_width),
        ParamArg::int("M_ID_WIDTH", conn.id_width),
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

/// Declare the parent master on each channel. Shared memories and
/// hmaps also need a crossbar, with signals grouped by AXI field.
pub(super) fn add_m_axi(
    module: &mut Declarations<'_>,
    source: &ModulePorts<'_>,
    name: &str,
    conn: &MMapConnection,
    wires: &WireNames,
) -> Result<(), BuilderError> {
    let bus = source.controls.memory(name);
    let count = conn.geometry.channels().map(|(count, _)| count);
    let mut masters = Vec::with_capacity(count.unwrap_or(0) as usize);
    for channel in crate::rtl_state::child_memory_channels(count) {
        let port = memory_channel(&bus, channel);
        declare_master(module, source, &port, conn.bus_width, conn.id_width)?;
        for pin in m_axi_ports() {
            if let Some(value) = pin.tie_off {
                module.drive(master_pin(&port, pin.suffix), Expr::lit(value));
            }
        }
        // The direct case has exactly one unindexed master.
        if !conn.needs_crossbar() {
            return Ok(());
        }
        masters.push(port);
    }
    let name = format!("axi_crossbar__{bus}");
    let mut core =
        super::clocked("axi_crossbar", name, "rst").with_params(crossbar_parameters(conn));
    // Translate only hmap addresses from their zero-based regions.
    let region_width = conn.geometry.channel_addr_width();
    crossbar_side(&mut core, &masters, true, |name, port| {
        let signal = master_pin(name, port.suffix);
        let (AxiWidth::Address, Some(width)) = (port.width_rule(), region_width) else {
            return Ok(signal);
        };
        let raw = format!("{}bus_raw_{signal}", wires.prefix);
        super::add_wire(module, &raw, AXI_ADDR_WIDTH)?;
        let wire = Expr::ident(&raw);
        let local = if width < AXI_ADDR_WIDTH {
            super::bit_range(wire, width - 1, 0)
        } else {
            wire
        };
        module.drive(
            signal,
            Expr::plus(Expr::ident(wires.offset(Some(source), name)), local),
        );
        Ok(raw)
    })?;
    let slaves = (0..conn.slave_count)
        .map(|i| wires.slave(&bus, i))
        .collect::<Vec<_>>();
    crossbar_side(&mut core, &slaves, false, |prefix, port| {
        let wire = [prefix, port.suffix].concat();
        module.require_wire(
            &wire,
            port.width(conn.bus_width, AXI_ADDR_WIDTH, conn.slave_id_width),
        )?;
        Ok(wire)
    })?;
    module.add_instance(core);
    Ok(())
}

/// Address bits of the smallest region `axi_crossbar_addr.v` decodes: it
/// rejects an `M_ADDR_WIDTH` below 12, and one of 0 disables the region.
const CROSSBAR_MIN_ADDR_WIDTH: u32 = 12;

pub(super) fn validate_crossbar(name: &str, conn: &MMapConnection) -> Result<(), CodegenError> {
    if let Some(width) = conn
        .geometry
        .channel_addr_width()
        .filter(|&w| w < CROSSBAR_MIN_ADDR_WIDTH)
    {
        return Err(CodegenError::InvalidMmapConnection(format!(
            "hmap `{name}` has {}-byte channels; its M-AXI crossbar decodes \
             channels of at least {} bytes (chan_size * sizeof(T))",
            1u64 << width,
            1u64 << CROSSBAR_MIN_ADDR_WIDTH
        )));
    }
    Ok(())
}

fn crossbar_side(
    core: &mut ModuleInstance,
    names: &[impl AsRef<str>],
    master: bool,
    mut signal: impl FnMut(&str, &AxiPort) -> Result<String, BuilderError>,
) -> Result<(), BuilderError> {
    let side = if master { "m_axi" } else { "s_axi" };
    let pin = |suffix| {
        let mut name = [side, suffix].concat();
        name.make_ascii_lowercase();
        name
    };
    let count = names.len();
    let args = &mut core.ports;
    for port in m_axi_ports() {
        let value = match port.tie_off {
            Some(_) if master => Expr::lit(""),
            Some(value) => replicate(count, value),
            None => {
                let mut fields = Vec::with_capacity(count);
                for name in names {
                    fields.push(Expr::ident(signal(name.as_ref(), port)?));
                }
                packed(fields)
            }
        };
        args.push(PortArg::new(pin(port.suffix), value));
    }
    // USER follows the payload. Tie inputs low and leave outputs open.
    for channel in AxiChannel::all() {
        let field = |suffix| [side, "_", channel.rtl_name(), suffix].concat();
        let value = if channel.flows_to_memory() == master {
            Expr::lit("")
        } else {
            Expr::lit(format!("{count}'b0"))
        };
        args.push(PortArg::new(field("user"), value));
        if master && matches!(channel, AxiChannel::WriteAddress | AxiChannel::ReadAddress) {
            args.push(PortArg::new(field("region"), Expr::lit("")));
        }
    }
    Ok(())
}

/// Requests drive the unused high ID bits low. Responses return only
/// the ID bits carried by the corresponding request.
pub(super) fn slave_signal(
    module: &mut Declarations<'_>,
    prefix: &str,
    port: &AxiPort,
    target: u32,
    ids: [u32; 2],
) -> Expr {
    let wire = Expr::ident([prefix, port.suffix].concat());
    let AxiWidth::Id { write } = port.width_rule() else {
        return wire;
    };
    let child = ids[usize::from(write)];
    if child >= target {
        return wire;
    }
    if port.direction == PortDir::Output {
        module.assign(
            super::bit_range(wire.clone(), target - 1, child),
            Expr::int_const(target - child, 0),
        );
    }
    super::bit_range(wire, child - 1, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{
        channelized, hls, memory_tasks, mmap_port, nested_shared_mmap, typed_mmap_port,
    };
    use crate::rtl_fixture::{empty_module, RtlAssertions};
    use crate::rtl_state::TopologyWithRtl;
    use tapa_protocol::AXI_ID_WIDTH;
    use tapa_rtl::VerilogModule;

    fn topology(width: u32, channels: Option<u32>, copies: usize) -> TopologyWithRtl {
        let port = |name| typed_mmap_port(name, "elem*", width);
        let memory = match channels {
            None => port("mem"),
            Some(n) => channelized(port("mem"), n, 1024),
        };
        TopologyWithRtl::from(hls(memory_tasks("leaf", memory, port("data"), copies)))
    }

    fn connection(state: &TopologyWithRtl) -> MMapConnection<'_> {
        state
            .interfaces()
            .connections("top")
            .unwrap()
            .remove("mem")
            .unwrap()
    }

    #[track_caller]
    fn check_crossbar(name: &str, state: &TopologyWithRtl, expected: &[&str]) -> String {
        let conn = &connection(state);
        let mut module = empty_module("top");
        let source = empty_module("source");
        let pins = ModulePorts::new(&source.inner, None);
        let wires = WireNames {
            prefix: "__tapa_".into(),
            ..WireNames::default()
        };
        add_m_axi(&mut module.declarations(), &pins, name, conn, &wires).unwrap();
        let text = module.emit().unwrap();
        text.assert_contains(expected);
        text
    }

    #[test]
    fn crossbar_depends_on_live_slaves_and_channel_shape() {
        for (channels, copies, needed) in [
            (None, 1, Some(false)),
            (None, 2, Some(true)),
            (Some(1), 1, Some(true)),
            (Some(2), 2, Some(true)),
            (Some(1), 0, None),
        ] {
            let state = topology(32, channels, copies);
            let conns = state.interfaces().connections("top").unwrap();
            assert_eq!(conns.get("mem").map(MMapConnection::needs_crossbar), needed);
        }
    }

    #[test]
    fn crossbar_params_structure() {
        let state = topology(64, None, 2);
        check_crossbar(
            "mem",
            &state,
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
        let state = topology(64, None, 3);
        check_crossbar("mem", &state, &[".S_ID_WIDTH(1)", ".M_ID_WIDTH(3)"]);
    }

    #[test]
    fn crossbar_core_receives_both_dimensions() {
        let state = topology(32, Some(2), 3);
        check_crossbar(
            "mem",
            &state,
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
        let state = topology(512, None, 2);
        check_crossbar(
            "mem",
            &state,
            &[
                "wire [63:0] __tapa_bus_slave_mem_s0_ARADDR;",
                "wire [63:0] __tapa_bus_slave_mem_s0_AWADDR;",
                "wire [511:0] __tapa_bus_slave_mem_s0_WDATA;",
                "wire [63:0] __tapa_bus_slave_mem_s0_WSTRB;",
                "wire __tapa_bus_slave_mem_s0_RID;",
            ],
        );
    }

    #[test]
    fn nested_slaves_share_id_width_and_keep_their_thread_counts() {
        let state = TopologyWithRtl::from(nested_shared_mmap(mmap_port("mem"), "data"));
        check_crossbar(
            "mem",
            &state,
            &[
                ".S_THREADS({32'd2, 32'd1})",
                "wire [1:0] __tapa_bus_slave_mem_s1_ARID;",
                "wire __tapa_bus_slave_mem_s1_ARVALID;",
                "wire __tapa_bus_slave_mem_s1_AWVALID;",
                "wire [31:0] __tapa_bus_slave_mem_s1_WDATA;",
            ],
        );
    }

    #[test]
    fn add_m_axi_ports_sanitizes_indexed_names() {
        let mut module = empty_module("top");
        add_m_axi_ports_with_id_width(&mut module, "chan[0]", 512, 64, AXI_ID_WIDTH).unwrap();
        let text = module.emit().unwrap();
        text.assert_contains(&["m_axi_chan_0_ARADDR"])
            .assert_excludes(&["m_axi_chan[0]"]);
    }

    #[test]
    fn add_m_axi_ports_uses_explicit_id_width() {
        let mut module = empty_module("top");
        add_m_axi_ports_with_id_width(&mut module, "mem", 512, 64, 2).unwrap();
        let text = module.emit().unwrap();
        text.assert_contains(&["m_axi_mem_ARID", "[1:0] m_axi_mem_ARID"]);
    }

    #[test]
    fn add_m_axi_ports_uses_stable_channel_order() {
        let mut module = empty_module("top");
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
        let state = topology(32, None, 2);
        let text = check_crossbar(
            "chan[0]",
            &state,
            &["axi_crossbar__chan_0", "m_axi_chan_0_ARADDR"],
        );
        assert!(!text.contains("chan[0]"), "got:\n{text}");
    }

    #[test]
    fn crossbar_instance_connects_multiple_parent_channels() {
        let state = topology(512, Some(2), 2);
        check_crossbar("mat_a", &state,
            &[
                ".m_axi_araddr({__tapa_bus_raw_m_axi_mat_a_1_ARADDR, __tapa_bus_raw_m_axi_mat_a_0_ARADDR})",
                ".M_BASE_ADDR({64'd65536, 64'd0})",
                ".s_axi_araddr({__tapa_bus_slave_mat_a_s1_ARADDR, __tapa_bus_slave_mat_a_s0_ARADDR})",
            ],
        );
    }

    #[test]
    fn crossbar_rtl_generation() {
        let state = topology(32, None, 2);
        let rtl = check_crossbar(
            "mem",
            &state,
            &[
                "axi_crossbar #(",
                ".M_ADDR_WIDTH({1{32'd64}})",
                ".s_axi_araddr({__tapa_bus_slave_mem_s1_ARADDR, __tapa_bus_slave_mem_s0_ARADDR})",
                ".m_axi_araddr(m_axi_mem_ARADDR)",
            ],
        );
        let other = topology(128, None, 2);
        assert_ne!(
            crossbar_parameters(&connection(&state)),
            crossbar_parameters(&connection(&other))
        );
        let core =
            VerilogModule::parse(crate::support_assets::FILES["rtl/axi_crossbar.v"]).unwrap();
        for pin in core.ports {
            let name = pin.name;
            assert_eq!(rtl.matches(&format!(".{name}(")).count(), 1, "{name}");
        }
        assert!(rtl.contains("endmodule"), "got:\n{rtl}");
    }

    #[test]
    fn crossbar_rtl_exposes_multi_channel_base_addresses() {
        let state = topology(32, Some(2), 2);
        check_crossbar("mem", &state,
            &[
                ".M_ADDR_WIDTH({2{32'd12}})",
                ".M_BASE_ADDR({64'd4096, 64'd0})",
                ".m_axi_araddr({__tapa_bus_raw_m_axi_mem_1_ARADDR, __tapa_bus_raw_m_axi_mem_0_ARADDR})",
            ],
        );
    }
}
