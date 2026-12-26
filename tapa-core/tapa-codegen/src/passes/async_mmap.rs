//! Async mmap bridge wiring.
//!
//! Lower HLS tasks expose `tapa::async_mmap` as FIFO-style channels
//! (`mem_read_addr_s_din`, `mem_read_data_s_dout`, etc.).  Parent tasks
//! connect those channels to the shared AXI fabric through `async_mmap`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use tapa_ir::ArgCategory;
use tapa_ir::AxiChannel::{self, ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};
use tapa_protocol::{
    stream_ports, stream_signals, PortDir, StreamPort, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK,
    M_AXI_PREFIX,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::Port;

use super::m_axi::channel_info;
use crate::rtl_state::routing_id_bits;
use crate::state::ModulePorts;

const READ: [AxiChannel; 2] = [ReadAddress, ReadData];
const WRITE: [AxiChannel; 3] = [WriteAddress, WriteData, WriteResponse];

/// FIFO-side order shared with port-only custom RTL shells.
pub fn fifo_channels() -> impl Iterator<Item = AxiChannel> {
    READ.into_iter().chain(WRITE)
}

pub type FifoMembers<'a> = HashMap<(&'a str, AxiChannel), FifoChannel<'a>>;

/// First physical pin for each FIFO connection. HLS may retain both the
/// primary and peek inputs in either order, and multiple activity outputs.
#[derive(Default)]
pub struct FifoChannel<'a> {
    // Both protocols put data first. Each pair lists the primary before peek.
    pins: [[Option<&'a Port>; 2]; tapa_protocol::ISTREAM_PORTS.len()],
    offset: Option<&'a Port>,
    unused_peek: Option<&'a Port>,
    // Only explicit zeros on every activity output prove a channel idle.
    idle: Option<bool>,
    present: bool,
}

/// Group FIFO pins in declaration order once per module. The longest
/// declared memory prefix wins. Keep matching undeclared prefixes for
/// custom modules without a complete task signature.
fn fifo_members<'a>(child: &ModulePorts<'a>) -> FifoMembers<'a> {
    let ports = child.task.into_iter().flat_map(|task| &task.ports);
    let streams = ports.clone().any(|p| p.cat.is_stream());
    let mut declared = HashSet::new();
    let mut offsets = HashSet::new();
    for port in ports.filter(|p| p.cat.is_mmap_like()) {
        let name = sanitize_array_name(&port.name);
        if port.cat == ArgCategory::AsyncMmap {
            declared.insert(name);
        } else if let (_, MmapPins::Direct(pin)) = MmapPins::resolve(Some(child), &name, port.cat) {
            // A direct address can itself be named mem_read_addr_aux_offset.
            if let Some(pin) = child.pin(&pin) {
                offsets.insert(pin.name.as_str());
            }
        }
    }
    let mut members = FifoMembers::new();
    let reported = child.module.leaf_ports.as_ref();
    for (physical, pin) in child.bus_ports() {
        if offsets.contains(pin.name.as_str()) {
            continue;
        }
        let name = reported
            .and_then(|p| p.async_inputs.get(physical))
            .map_or(physical, String::as_str);
        for (i, _) in name.rmatch_indices('_') {
            let base = &name[..i];
            let member = &name[i + 1..];
            let Some((channel, tail)) = fifo_channels()
                .find_map(|c| member.strip_prefix(channel_info(c).fifo).map(|t| (c, t)))
            else {
                continue;
            };
            let writes = channel.flows_to_memory();
            let address = matches!(channel, ReadAddress | WriteAddress);
            let signal = stream_ports(writes)
                .iter()
                .enumerate()
                .find(|(_, p)| tail.ends_with(p.suffix));
            let entry = members.entry((base, channel));
            match signal {
                Some((_, p)) if streams && child.is_stream_pin(name, p.suffix, writes) => {}
                Some((i, p)) => {
                    let group = entry.or_default();
                    group.present = true;
                    let peek = tail.starts_with("_peek");
                    if !peek || (!writes && p.direction == PortDir::Input) {
                        group.pins[i][usize::from(peek)].get_or_insert(pin);
                    }
                    if !peek && !p.is_data && p.direction == PortDir::Output {
                        let zero = child.module.unconditionally_zero_driven_names();
                        *group.idle.get_or_insert(true) &= zero.contains(name);
                    }
                }
                None if tail.ends_with("_offset") => {
                    let group = entry.or_default();
                    group.present = true;
                    if address {
                        group.offset.get_or_insert(pin);
                    }
                }
                None if writes && tail == "_peek" => {
                    entry.or_default().unused_peek.get_or_insert(pin);
                }
                None => {}
            }
            if declared.contains(base) {
                break;
            }
        }
    }
    members
}

/// AXI directions that survive synthesis in one FIFO-style async mmap leaf.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnabledAxiDirections {
    pub read: bool,
    pub write: bool,
}

impl EnabledAxiDirections {
    pub(crate) fn contains(self, channel: AxiChannel) -> bool {
        if READ.contains(&channel) {
            self.read
        } else {
            self.write
        }
    }
}

pub(super) fn bridge_owner(name: &str) -> Option<&str> {
    fifo_channels().find_map(|ch| name.strip_suffix(channel_info(ch).fifo)?.strip_suffix('_'))
}

// The routed AXI prefix is already private. Its routed FIFO bases end in
// `_child`, so the other two suffixes cannot collide with those or each other.
impl super::WirePrefixes {
    pub(super) fn bridge_base<'a>(&self, base: &'a str, ring: bool) -> Cow<'a, str> {
        if self.reserved_bridges.contains(base)
            || ring && self.reserved_axi.contains(&super::m_axi::wire_prefix(base))
        {
            let owner = if ring { "ring" } else { "async" };
            Cow::Owned(format!("{}{base}_{owner}", self.axi))
        } else {
            Cow::Borrowed(base)
        }
    }
}

// The ring and AXI passes already supply a physical wire prefix.
fn signal_name(base: &str, channel: AxiChannel, suffix: &str) -> String {
    format!("{base}_{}_{suffix}", channel_info(channel).fifo)
}

/// The bridge and its user have opposite FIFO port directions.
fn fifo_portargs(
    connect: impl Fn(AxiChannel, StreamPort) -> Expr + Copy,
) -> impl Iterator<Item = PortArg> {
    fifo_channels().flat_map(move |channel| {
        stream_signals(
            channel_info(channel).fifo,
            stream_ports(channel.flows_to_memory()),
        )
        .map(move |(name, pin)| PortArg::new(name, connect(channel, pin)))
    })
}

pub fn bridge_base_from_m_axi_prefix(prefix: &str) -> &str {
    prefix.strip_prefix(M_AXI_PREFIX).unwrap_or(prefix)
}

/// Floorplanning and child wiring must agree on which interface owns the
/// bus, even if synthesis retains FIFO pins alongside a direct interface.
pub enum MmapPins {
    /// The offset selects a full compact bundle.
    Direct(String),
    /// An async child without an offset connects only declared AXI pins.
    Partial(Vec<&'static tapa_protocol::AxiPort>),
    Fifo,
}

impl MmapPins {
    /// Return the physical master together with its selected interface.
    /// Only the alias table looks up the original logical port.
    pub(crate) fn resolve<'a>(
        child: Option<&'a ModulePorts<'_>>,
        logical: &'a str,
        category: ArgCategory,
    ) -> (&'a str, Self) {
        let port = child.map_or(logical, |child| child.pins.memory(logical));
        let direct = |pin| (port, Self::Direct(pin));
        if let Some(pin) = child.and_then(|c| c.pin(c.pins.memory_offset(logical)?)) {
            return direct(pin.name.clone());
        }
        let fallback = match tapa_protocol::direct_offset_port(port, |pin| {
            child.is_some_and(|child| child.bus_pin(pin).is_some())
        }) {
            Ok(pin) => return direct(pin),
            Err([fallback, _]) => fallback,
        };
        // An upper PL shell may have escaped an address owned by a scalar.
        if let Some(pin) = child.and_then(|child| child.address_pin(port)) {
            return direct(pin.name.clone());
        }
        let alias = || child?.pins.renamed_input(port);
        if category == ArgCategory::Mmap {
            return direct(alias().map_or(fallback, str::to_owned));
        }
        let pins: Vec<_> = child
            .into_iter()
            .flat_map(|child| super::m_axi::declared_axi(child, &format!("{M_AXI_PREFIX}{port}")))
            .filter_map(|(entry, pin)| pin.map(|_| entry))
            .collect();
        if pins.is_empty() {
            (port, Self::Fifo)
        } else {
            alias().map_or((port, Self::Partial(pins)), |pin| direct(pin.to_owned()))
        }
    }
}

// Object layout reserves whole bytes above the beat for EoT and alignment.
// Bit-packed and unresolved tokens use the original single EoT bit.
fn token_padding(width: Option<u32>, data_width: u32) -> u32 {
    width
        .and_then(|bits| bits.checked_sub(data_width))
        .filter(|&extra| extra > 0 && extra.is_multiple_of(8))
        .unwrap_or(1)
}

fn child_connection_expr(base: &str, channel: AxiChannel, pin: StreamPort, padding: u32) -> Expr {
    let signal = Expr::ident(signal_name(base, channel, pin.suffix));
    if pin.is_data && pin.direction == PortDir::Input {
        Expr::concat(vec![Expr::lit(format!("{padding}'b0")), signal])
    } else {
        signal
    }
}

/// Wire the selected physical pins in protocol order.
pub(super) fn connect_child(
    module: &ModulePorts<'_>,
    port: &str,
    base: &str,
    offset: &str,
    data_width: u32,
    args: &mut Vec<PortArg>,
) -> Option<Bridge> {
    Bridge::from_fifo(module, port, data_width, |channel, group| {
        for (&signal, pins) in stream_ports(channel.flows_to_memory())
            .iter()
            .zip(group.pins)
        {
            for pin in pins.into_iter().flatten() {
                let padding = if channel == ReadData && signal.is_data {
                    token_padding(module.pin_width(&pin.name), data_width)
                } else {
                    1
                };
                args.push(PortArg::new(
                    &pin.name,
                    child_connection_expr(base, channel, signal, padding),
                ));
            }
        }
        if let Some(pin) = group.unused_peek {
            args.push(super::unused_peek(module, pin));
        }
        if let Some(pin) = group.offset {
            args.push(PortArg::signal(&pin.name, offset));
        }
    })
}

/// Present FIFO pins and enabled AXI halves are separate facts. HLS can
/// retain the pins for a disabled half with all its activity tied low.
pub struct Bridge {
    /// Actual FIFO widths on the child side, in protocol order.
    channels: BTreeMap<AxiChannel, u32>,
    pub(crate) enabled: EnabledAxiDirections,
    data_width: u32,
    request_width: u32,
}

impl Bridge {
    pub(crate) fn from_fifo(
        module: &ModulePorts<'_>,
        port: &str,
        data_width: u32,
        mut wire: impl FnMut(AxiChannel, &FifoChannel<'_>),
    ) -> Option<Self> {
        let fifos = module.async_fifos.get_or_init(|| fifo_members(module));
        let width = |channel| {
            let primary = fifos.get(&(port, channel))?.pins[0][0]?;
            module.pin_width(&primary.name)
        };
        let channels = fifo_channels().filter_map(|channel| {
            let group = fifos.get(&(port, channel))?;
            // Even an otherwise absent channel can have an unused peek pin.
            wire(channel, group);
            group.present.then_some((channel, group.idle != Some(true)))
        });
        let bridge = Self::new(data_width, AXI_ADDR_WIDTH, channels, width);
        (!bridge.channels.is_empty()).then_some(bridge)
    }

    pub(super) fn ring(read: bool, data_width: u32, request_width: u32) -> Self {
        let channels = if read { &READ[..] } else { &WRITE[..] };
        let active = channels.iter().map(|&channel| (channel, true));
        Self::new(data_width, request_width, active, |_| None)
    }

    /// Ring movers use the same token widths as leaves without HLS padding.
    fn new(
        data_width: u32,
        default_request_width: u32,
        present: impl Iterator<Item = (AxiChannel, bool)>,
        measured: impl Fn(AxiChannel) -> Option<u32>,
    ) -> Self {
        // Both pipelines share a request format. An opaque address inherits
        // the width of its peer.
        let read = measured(ReadAddress);
        let write = measured(WriteAddress);
        let request_width = read.max(write).unwrap_or(default_request_width);
        let mut enabled = EnabledAxiDirections::default();
        let mut channels = BTreeMap::new();
        for (channel, active) in present {
            let width = match channel {
                ReadAddress => read.unwrap_or(request_width),
                WriteAddress => write.unwrap_or(request_width),
                ReadData => data_width,
                WriteData => data_width
                    .checked_add(token_padding(measured(channel), data_width))
                    .expect("validated data FIFO width"),
                WriteResponse => u8::BITS,
            };
            channels.insert(channel, width);
            if READ.contains(&channel) {
                enabled.read |= active;
            } else {
                enabled.write |= active;
            }
        }
        Self {
            channels,
            enabled,
            data_width,
            request_width,
        }
    }

    pub(super) fn user_portargs<'a>(&'a self, base: &'a str) -> impl Iterator<Item = PortArg> + 'a {
        fifo_portargs(move |channel, pin| {
            if self.channels.contains_key(&channel) {
                Expr::ident(signal_name(base, channel, pin.suffix))
            } else if pin.direction == PortDir::Input {
                Expr::lit("'d0")
            } else {
                Expr::lit("")
            }
        })
    }

    fn connection(&self, base: &str, channel: AxiChannel, pin: StreamPort) -> Expr {
        let Some(&width) = self.channels.get(&channel) else {
            return super::idle_stream_pin(pin, PortDir::Output);
        };
        let signal = Expr::ident(signal_name(base, channel, pin.suffix));
        match (channel, pin.is_data) {
            (WriteData, true) => Expr::range(
                signal,
                Expr::int(u64::from(self.data_width.saturating_sub(1))),
                Expr::int(0),
            ),
            (ReadAddress | WriteAddress, true) if width < self.request_width => {
                // A bare address requests one element. Zero-extend an
                // explicit count so that even a count of zero survives.
                let extra = self.request_width - width;
                let high = Expr::int_const(extra, u64::from(width == AXI_ADDR_WIDTH));
                Expr::concat(vec![high, signal])
            }
            _ => signal,
        }
    }

    fn signals<'a>(&'a self, base: &'a str) -> impl Iterator<Item = (String, u32)> + 'a {
        self.channels.iter().flat_map(move |(&channel, &width)| {
            super::fifos::stream_wires(
                signal_name(base, channel, ""),
                width,
                stream_ports(channel.flows_to_memory()),
            )
        })
    }

    /// A child supplies the active wire prefix, ID width and instance name. Idle
    /// directions bypass any pipeline. Rings drive their own address
    /// attributes and use the top port directly in both directions.
    pub(super) fn instantiate(
        &self,
        module: &mut Declarations<'_>,
        bridge_base: &str,
        bus: &str,
        child: Option<(&str, u32)>,
        instance_name: String,
        reset: Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        for (wire, bits) in self.signals(bridge_base) {
            module.require_wire(wire, bits)?;
        }
        let direct = super::m_axi::wire_prefix(bus);
        let ring = child.is_none();
        let (active, wire_id_width) = child.unwrap_or((&direct, AXI_ID_WIDTH));
        let data_width = self.data_width;
        let request_width = self.request_width;
        let max_burst_len = 8192_u32
            .checked_div(data_width)
            .unwrap_or(0)
            .saturating_sub(1);
        let mut params = vec![
            ParamArg::int("DataWidth", data_width),
            ParamArg::int("DataWidthBytesLog", routing_id_bits(data_width / 8)),
            ParamArg::int("AddrWidth", AXI_ADDR_WIDTH),
            ParamArg::int("WaitTimeWidth", 2u32),
            ParamArg::int("MaxWaitTime", 3u32),
            ParamArg::int("BurstLenWidth", 8u32),
            ParamArg::int("MaxBurstLen", max_burst_len),
            ParamArg::int("EnableReadChannel", self.enabled.read),
            ParamArg::int("EnableWriteChannel", self.enabled.write),
        ];
        if request_width > AXI_ADDR_WIDTH {
            params.push(ParamArg::int("ReqLenWidth", request_width - AXI_ADDR_WIDTH));
        }

        let mut ports = vec![
            PortArg::signal("clk", HANDSHAKE_CLK),
            PortArg::new("rst", reset),
        ];

        // The bridge's AXI side lists writes first.
        for channel in WRITE.into_iter().chain(READ) {
            let channel_prefix = if self.enabled.contains(channel) {
                active
            } else {
                &direct
            };
            for port in channel_info(channel).ports {
                let connection = if port.is_compact || ring {
                    super::m_axi::slave_signal(
                        channel_prefix,
                        port,
                        Some((wire_id_width, AXI_ID_WIDTH)),
                    )
                } else {
                    Expr::lit("")
                };
                ports.push(PortArg::new(format!("m_axi{}", port.suffix), connection));
            }
        }

        ports.extend(fifo_portargs(|channel, pin| {
            self.connection(bridge_base, channel, pin)
        }));
        module.add_instance(
            ModuleInstance::new("async_mmap", instance_name)
                .with_params(params)
                .with_ports(ports),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapa_rtl::VerilogModule;

    fn bridge(module: &VerilogModule) -> Option<Bridge> {
        Bridge::from_fifo(&ModulePorts::new(module, None, None), "mem", 512, |_, _| {})
    }

    #[test]
    fn active_channels_detects_present_ports() {
        let module = VerilogModule::parse(
            "module child(\n\
             input wire ap_clk,\n\
             output wire [63:0] mem_read_addr_s_din,\n\
             input wire mem_read_data_s_dout,\n\
             output wire mem_write_addr_s_din,\n\
             output wire mem_write_data_s_din,\n\
             input wire mem_write_resp_s_dout\n\
             ); endmodule",
        )
        .unwrap();
        let widths = bridge(&module).unwrap().channels;
        assert!(widths.into_keys().eq(fifo_channels()));
    }

    #[test]
    fn active_channels_empty_when_no_ports() {
        let module = VerilogModule::parse("module child(input wire ap_clk); endmodule").unwrap();
        assert!(bridge(&module).is_none());
    }

    #[test]
    fn enabled_directions_only_prunes_proven_zero_activity() {
        let module = VerilogModule::parse(
            "module child(\n\
             output wire mem_read_addr_s_write,\n\
             output wire mem_read_data_s_read,\n\
             output wire mem_write_addr_s_write,\n\
             output wire mem_write_data_s_write,\n\
             output wire mem_write_resp_s_read\n\
             );\n\
             assign mem_read_addr_s_write = live_read;\n\
             assign mem_read_data_s_read = live_read;\n\
             assign mem_write_addr_s_write = 1'b0;\n\
             assign mem_write_data_s_write = 1'h0;\n\
             assign mem_write_resp_s_read = 1'd0;\n\
             endmodule",
        )
        .unwrap();

        assert_eq!(
            bridge(&module).unwrap().enabled,
            EnabledAxiDirections {
                read: true,
                write: false,
            }
        );
    }

    #[test]
    fn commented_or_indirect_zero_assign_is_not_proof() {
        let module = VerilogModule::parse(
            "module child(\n\
             output wire mem_read_addr_s_write,\n\
             output wire mem_read_data_s_read\n\
             );\n\
             // assign mem_read_addr_s_write = 1'b0;\n\
             assign mem_read_addr_s_write = disabled;\n\
             assign disabled = 1'b0;\n\
             /* assign mem_read_data_s_read = 1'b0; */\n\
             assign mem_read_data_s_read = disabled;\n\
             endmodule",
        )
        .unwrap();

        assert!(bridge(&module).unwrap().enabled.read);
    }

    #[test]
    fn conditional_or_procedural_zero_activity_stays_enabled() {
        for body in [
            "`ifdef OFF\n\
             `ifndef FAST\n\
             `endif\n\
             assign mem_read_addr_s_write = 1'b0;\n\
             `else\n\
             assign mem_read_data_s_read = 1'b0;\n\
             `endif",
            "generate if (ENABLE) begin : conditional\n\
             assign unused = 1'b0;\n\
             assign mem_read_addr_s_write = 1'b0;\n\
             assign mem_read_data_s_read = 1'b0;\n\
             end endgenerate",
            "initial begin\n\
             mem_read_addr_s_write = 1'b0;\n\
             mem_read_data_s_read = 1'b0;\n\
             end",
            "assign mem_read_addr_s_write = 1'b0;\n\
             assign mem_read_data_s_read = 1'b0;\n\
             always @(*) mem_read_addr_s_write = live_read;",
        ] {
            let source = format!(
                "module child #(parameter ENABLE = 1)(\n\
                 output wire mem_read_addr_s_write,\n\
                 output wire mem_read_data_s_read,\n\
                 output wire mem_write_addr_s_write\n\
                 );\n{body}\nassign mem_write_addr_s_write = 1'b0;\nendmodule"
            );
            let module = VerilogModule::parse(&source).unwrap();
            assert_eq!(
                bridge(&module).unwrap().enabled,
                EnabledAxiDirections {
                    read: true,
                    write: false,
                },
                "only unconditional ties can disable a direction:\n{source}"
            );
        }
    }

    #[test]
    fn child_connection_expr_prepends_eot_for_data() {
        let expr = child_connection_expr("base", ReadData, stream_ports(false)[0], 1);
        let text = expr.to_string();
        assert!(text.contains("1'b0"), "expected EOT prepend, got: {text}");
        assert!(text.contains("base_read_data__dout"), "got: {text}");
    }

    #[test]
    fn child_connection_expr_no_eot_for_addr() {
        let expr = child_connection_expr("base", ReadAddress, stream_ports(true)[0], 1);
        let text = expr.to_string();
        assert_eq!(text, "base_read_addr__din");
    }

    #[test]
    fn bridge_discards_write_data_eot_explicitly() {
        let expr = Bridge::ring(false, 512, AXI_ADDR_WIDTH).connection(
            "base",
            WriteData,
            stream_ports(true)[0],
        );
        assert_eq!(expr.to_string(), "base_write_data__din[511:0]");
    }

    #[test]
    fn child_portargs_maps_peek_for_istream() {
        // Four i<17> lanes occupy 128 bits in memory. HLS aligns the
        // token's EoT field to another 32 bits on both read pins.
        let mut module = VerilogModule::parse(
            "module child(\n\
             input wire ap_clk,\n\
             input wire [159:0] mem_read_data_s_dout,\n\
             input wire mem_read_data_s_empty_n,\n\
             output wire mem_read_data_s_read,\n\
             input wire [159:0] mem_read_data_peek_dout,\n\
             input wire mem_read_data_peek_empty_n,\n\
             output wire mem_read_data_peek_read\n\
             );\n\
             assign mem_read_data_s_read = ap_clk;\n\
             assign mem_read_data_peek_read = 1'b0;\n\
             endmodule",
        )
        .unwrap();
        for _ in 0..2 {
            let mut ports = Vec::new();
            let pins = ModulePorts::new(&module, None, None);
            let bridge =
                connect_child(&pins, "mem", "chan", "chan_offset", 128, &mut ports).unwrap();
            assert_eq!(
                ports
                    .iter()
                    .map(|p| p.port_name.as_str())
                    .collect::<Vec<_>>(),
                [
                    "mem_read_data_s_dout",
                    "mem_read_data_peek_dout",
                    "mem_read_data_s_empty_n",
                    "mem_read_data_peek_empty_n",
                    "mem_read_data_s_read",
                ]
            );
            for data in &ports[..2] {
                assert_eq!(data.connection.to_string(), "{32'b0, chan_read_data__dout}");
            }
            assert!(bridge.enabled.read);
            module.ports.reverse();
        }
    }

    #[test]
    fn child_portargs_ties_off_ostream_peek_artifact() {
        let module = VerilogModule::parse(
            "module child(\n\
             output wire [159:0] mem_write_data_s_din,\n\
             input wire mem_write_data_s_full_n,\n\
             output wire mem_write_data_s_write,\n\
             input wire [159:0] mem_write_data_peek\n\
             ); endmodule",
        )
        .unwrap();
        let mut ports = Vec::new();
        let pins = ModulePorts::new(&module, None, None);
        let bridge = connect_child(&pins, "mem", "chan", "chan_offset", 128, &mut ports).unwrap();
        assert_eq!(
            bridge.signals("chan").next(),
            Some(("chan_write_data__din".into(), 160))
        );
        let peek = ports
            .iter()
            .find(|port| port.port_name == "mem_write_data_peek")
            .expect("output peek binding");
        assert_eq!(peek.connection.to_string(), "160'd0");
    }

    fn instantiate(bridge: &Bridge, prefix: &str) -> String {
        let module = VerilogModule::parse("module top(); endmodule").unwrap();
        let mut mm = tapa_rtl::mutation::MutableModule::from_parsed(module);
        bridge
            .instantiate(
                &mut mm.declarations(),
                "chan",
                "chan",
                Some((prefix, AXI_ID_WIDTH)),
                "chan__m_axi".into(),
                Expr::ident("bridge_reset"),
            )
            .unwrap();
        mm.emit().unwrap()
    }

    #[test]
    fn the_bridge_preserves_element_and_burst_request_counts() {
        for (msb, write_msb, high) in [("95", 63, "32'd1"), ("REQUEST - 1", 71, "24'd0")] {
            let module = VerilogModule::parse(&format!(
                "module child #(parameter REQUEST = 96) (\n\
                 output wire [63:0] mem_read_addr_peek_din,\n\
                 output wire [{msb}:0] mem_read_addr_s_din,\n\
                 output wire [{write_msb}:0] mem_write_addr_s_din,\n\
                 input wire [512:0] mem_read_data_s_dout\n\
                 ); endmodule",
            ))
            .unwrap();
            let bridge = bridge(&module).unwrap();
            let wires: BTreeMap<_, _> = bridge.signals("chan").collect();
            assert_eq!(wires["chan_read_addr__din"], 96);
            assert_eq!(wires["chan_write_addr__din"], write_msb + 1);
            let rtl = instantiate(&bridge, "m_axi_chan");
            assert!(rtl.contains("ReqLenWidth(32)"), "got:\n{rtl}");
            let write = format!(".write_addr_din({{{high}, chan_write_addr__din}})");
            assert!(rtl.contains(&write), "got:\n{rtl}");
        }
    }

    #[test]
    fn add_bridge_signals_creates_wires() {
        let module = VerilogModule::parse("module top(); endmodule").unwrap();
        let mut mm = tapa_rtl::mutation::MutableModule::from_parsed(module);
        let mut bridge = Bridge::ring(true, 64, AXI_ADDR_WIDTH);
        bridge
            .channels
            .extend(Bridge::ring(false, 64, AXI_ADDR_WIDTH).channels);
        mm.require_wires(bridge.signals("chan").collect()).unwrap();
        let emitted = mm.emit().unwrap();
        assert!(emitted.contains("chan_read_addr__din"), "got:\n{emitted}");
        assert!(emitted.contains("chan_read_data__dout"), "got:\n{emitted}");
        assert!(
            emitted.contains("wire [64:0] chan_write_data__din"),
            "write-data EoT bit must reach the child:\n{emitted}"
        );
    }

    #[test]
    fn build_bridge_instance_has_async_mmap_params() {
        let module = VerilogModule::parse(
            "module child(output mem_read_addr_s_write, output mem_read_data_s_read); endmodule",
        )
        .unwrap();
        let bridge = bridge(&module).unwrap();
        let text = instantiate(&bridge, "__tapa_axi_chan_child");
        assert!(text.contains("async_mmap"), "got:\n{text}");
        assert!(!text.contains("ReqLenWidth"), "got:\n{text}");
        assert!(text.contains("DataWidth(512)"), "got:\n{text}");
        assert!(text.contains("BurstLenWidth(8)"), "got:\n{text}");
        assert!(text.contains("EnableReadChannel(1)"), "got:\n{text}");
        assert!(text.contains("EnableWriteChannel(0)"), "got:\n{text}");
        assert!(text.contains("chan__m_axi"), "got:\n{text}");
        assert!(text.contains(".rst(bridge_reset)"), "got:\n{text}");
        assert!(
            text.contains(".m_axi_ARADDR(__tapa_axi_chan_child_ARADDR)"),
            "got:\n{text}"
        );
        assert!(
            text.contains(".m_axi_AWADDR(m_axi_chan_AWADDR)"),
            "got:\n{text}"
        );
        assert!(text.contains(".m_axi_ARLOCK()"), "got:\n{text}");
        assert!(
            !text.contains("__tapa_axi_chan_child_ARLOCK"),
            "routed optional outputs must not create implicit wires:\n{text}"
        );
    }

    #[test]
    fn bridge_base_from_prefix_strips_m_axi() {
        assert_eq!(bridge_base_from_m_axi_prefix("m_axi_mem"), "mem");
        assert_eq!(bridge_base_from_m_axi_prefix("mem"), "mem");
    }
}
