//! Async mmap bridge wiring.
//!
//! Lower HLS tasks expose `tapa::async_mmap` as FIFO-style channels
//! (`mem_read_addr_s_din`, `mem_read_data_s_dout`, etc.).  Parent tasks
//! connect those channels to the shared AXI fabric through `async_mmap`.

use std::collections::{HashMap, HashSet};

use tapa_ir::port::sanitize_array_name;
use tapa_ir::ArgCategory;
use tapa_ir::AxiChannel::{self, ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};
use tapa_protocol::{
    stream_ports, stream_signals, PortDir, StreamPort, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK,
    M_AXI_PREFIX,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::Port;
use tapa_rtl::BuilderError;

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
            let claimed = |suffix| streams && child.is_stream_pin(physical, suffix, writes);
            match signal {
                Some((_, p)) if claimed(p.suffix) => {}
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
                None if writes && tail == "_peek" && !claimed("") => {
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

// The ring and AXI passes already supply a physical wire prefix.
fn signal_name(base: &str, channel: AxiChannel, suffix: &str) -> String {
    [base, "_", channel_info(channel).fifo, "_", suffix].concat()
}

/// The request includes any element count. Other payloads exclude
/// the stream token's padding and end marker.
pub const fn payload_width(channel: AxiChannel, data: u32, request: u32) -> u32 {
    match channel {
        ReadAddress | WriteAddress => request,
        ReadData | WriteData => data,
        WriteResponse => u8::BITS,
    }
}

/// A routed or shared interface already has a private prefix. On a
/// public master only the FIFO side needs a new base.
pub(super) fn bridge_wires<'a>(bus: &'a str, private: &str) -> std::borrow::Cow<'a, str> {
    match bus.strip_prefix(M_AXI_PREFIX) {
        Some(port) => [private, "bus_async_", port].concat().into(),
        None => bus.into(),
    }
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
            .flat_map(|child| super::m_axi::declared_axi(child, port))
            .filter_map(|(entry, pin)| pin.map(|_| entry))
            .collect();
        if pins.is_empty() {
            (port, Self::Fifo)
        } else {
            alias().map_or((port, Self::Partial(pins)), |pin| direct(pin.to_owned()))
        }
    }
}

// A child may omit EoT or expose the alignment above it. Only payload
// bits cross the bridge. An unresolved token keeps the default EoT bit.
fn child_connection_expr(base: &str, channel: AxiChannel, pin: StreamPort, padding: u32) -> Expr {
    let signal = Expr::ident(signal_name(base, channel, pin.suffix));
    if pin.is_data && pin.direction == PortDir::Input && padding != 0 {
        Expr::concat(vec![Expr::lit(format!("{padding}'b0")), signal])
    } else {
        signal
    }
}

/// Present FIFO pins and enabled AXI halves are separate facts. HLS can
/// retain the pins for a disabled half with all its activity tied low.
#[derive(Default)]
pub struct Bridge {
    // The five protocol channels have contiguous discriminants.
    widths: [Option<u32>; READ.len() + WRITE.len()],
    read: bool,
    write: bool,
    data_width: u32,
    request_width: u32,
}

impl Bridge {
    pub(crate) fn enabled(&self, channel: AxiChannel) -> bool {
        if READ.contains(&channel) {
            self.read
        } else {
            self.write
        }
    }

    /// Look up, check and optionally wire a physical child in protocol order.
    pub(crate) fn from_fifo(
        module: &ModulePorts<'_>,
        port: &str,
        data_width: u32,
        mut child: Option<(&str, &str, &mut Vec<PortArg>)>,
    ) -> Result<Option<Self>, BuilderError> {
        let fifos = module.async_fifos.get_or_init(|| fifo_members(module));
        let group = |c| fifos.get(&(port, c));
        let width = |c| module.pin_width(&group(c)?.pins[0][0]?.name);
        // Both address pipelines use the same request format. Only a
        // symbolic address inherits its peer's count width.
        let request_width = width(ReadAddress)
            .max(width(WriteAddress))
            .unwrap_or(AXI_ADDR_WIDTH);
        let mut bridge = Self {
            data_width,
            request_width,
            ..Self::default()
        };
        for channel in fifo_channels() {
            let Some(group) = group(channel) else {
                continue;
            };
            let writes = channel.flows_to_memory();
            let payload = payload_width(channel, data_width, AXI_ADDR_WIDTH);
            let mut measured = None;
            for (&signal, pins) in stream_ports(writes).iter().zip(group.pins) {
                for pin in pins.into_iter().flatten() {
                    let bits = module.check_fifo_pin(
                        pin,
                        signal.direction,
                        Some(signal.width(payload)),
                        signal.is_data,
                    )?;
                    if signal.is_data {
                        measured = bits;
                    }
                    if let Some((base, _, args)) = &mut child {
                        let padding = bits.map_or(1, |n| n.saturating_sub(payload));
                        args.push(PortArg::new(
                            &pin.name,
                            child_connection_expr(base, channel, signal, padding),
                        ));
                    }
                }
            }
            if let Some(pin) = group.unused_peek {
                module.unused_peek(pin, child.as_mut().map(|(_, _, args)| &mut **args))?;
            }
            if let Some(pin) = group.offset {
                module.check_fifo_pin(pin, PortDir::Input, Some(AXI_ADDR_WIDTH), true)?;
                if let Some((_, offset, args)) = &mut child {
                    args.push(PortArg::signal(&pin.name, *offset));
                }
            }
            if group.present {
                bridge.enable(channel, group.idle != Some(true), measured);
            }
        }
        Ok(bridge.widths.iter().any(Option::is_some).then_some(bridge))
    }

    pub(super) fn ring(read: bool, data_width: u32, request_width: u32) -> Self {
        let mut bridge = Self {
            data_width,
            request_width,
            ..Self::default()
        };
        for &channel in if read { &READ[..] } else { &WRITE[..] } {
            bridge.enable(channel, true, None);
        }
        bridge
    }

    fn enable(&mut self, channel: AxiChannel, active: bool, measured: Option<u32>) {
        let payload = payload_width(channel, self.data_width, self.request_width);
        let width = match channel {
            ReadAddress | WriteAddress => measured.unwrap_or(payload),
            WriteData => measured.unwrap_or(payload + 1),
            ReadData | WriteResponse => payload,
        };
        self.widths[channel as usize] = Some(width);
        if READ.contains(&channel) {
            self.read |= active;
        } else {
            self.write |= active;
        }
    }

    /// Pin directions are relative to the user. Tie off the user's
    /// inputs on a ring mover and its outputs on the bridge.
    pub(super) fn fifo_portargs<'a>(
        &'a self,
        base: &'a str,
        input: PortDir,
    ) -> impl Iterator<Item = PortArg> + 'a {
        fifo_channels().flat_map(move |channel| {
            stream_signals(
                channel_info(channel).fifo,
                stream_ports(channel.flows_to_memory()),
            )
            .map(move |(name, pin)| PortArg::new(name, self.connection(base, channel, pin, input)))
        })
    }

    fn connection(&self, base: &str, channel: AxiChannel, pin: StreamPort, input: PortDir) -> Expr {
        let Some(width) = self.widths[channel as usize] else {
            let request = self.request_width.max(AXI_ADDR_WIDTH);
            let payload = payload_width(channel, self.data_width, request);
            return super::fifos::idle_stream_pin(pin, input, payload);
        };
        let signal = Expr::ident(signal_name(base, channel, pin.suffix));
        // Only data entering the bridge needs conversion.
        match (channel, input == PortDir::Output && pin.is_data) {
            (WriteData, true) => super::bit_range(signal, self.data_width.saturating_sub(1), 0),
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
        fifo_channels()
            .filter_map(|channel| self.widths[channel as usize].map(|width| (channel, width)))
            .flat_map(move |(channel, width)| {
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
        direct: &str,
        child: Option<(&str, u32)>,
        instance_name: String,
        reset: Expr,
    ) -> Result<(), tapa_rtl::BuilderError> {
        for (wire, bits) in self.signals(bridge_base) {
            module.require_wire(wire, bits)?;
        }
        let ring = child.is_none();
        let (active, wire_id_width) = child.unwrap_or((direct, AXI_ID_WIDTH));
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
            ParamArg::int("EnableReadChannel", self.read),
            ParamArg::int("EnableWriteChannel", self.write),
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
            let channel_prefix = if self.enabled(channel) {
                active
            } else {
                direct
            };
            for port in channel_info(channel).ports {
                let connection = if port.tie_off.is_none() || ring {
                    super::m_axi::slave_signal(
                        module,
                        channel_prefix,
                        port,
                        wire_id_width,
                        [AXI_ID_WIDTH; 2],
                    )
                } else {
                    Expr::lit("")
                };
                ports.push(PortArg::new(["m_axi", port.suffix].concat(), connection));
            }
        }

        ports.extend(self.fifo_portargs(bridge_base, PortDir::Output));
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
    use crate::rtl_fixture::{empty_module, parse_module, RtlAssertions};
    use std::collections::BTreeMap;

    #[track_caller]
    fn bridge(source: &str) -> Option<Bridge> {
        let module = parse_module(source);
        let pins = ModulePorts::new(&module, None, None);
        Bridge::from_fifo(&pins, "mem", 512, None).unwrap()
    }

    #[test]
    fn active_channels_detects_present_ports() {
        let bridge = bridge(
            "module child(\n\
             input wire ap_clk,\n\
             output wire [63:0] mem_read_addr_s_din,\n\
             input wire [512:0] mem_read_data_s_dout,\n\
             output wire [63:0] mem_write_addr_s_din,\n\
             output wire [512:0] mem_write_data_s_din,\n\
             input wire [8:0] mem_write_resp_s_dout\n\
             ); endmodule",
        )
        .unwrap();
        assert!(bridge.widths.iter().all(Option::is_some));
    }

    #[test]
    fn active_channels_empty_when_no_ports() {
        assert!(bridge("module child(input wire ap_clk); endmodule").is_none());
    }

    #[test]
    fn enabled_directions_only_prunes_proven_zero_activity() {
        let bridge = bridge(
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

        assert!(bridge.read && !bridge.write);
    }

    #[test]
    fn commented_or_indirect_zero_assign_is_not_proof() {
        let bridge = bridge(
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

        assert!(bridge.read);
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
            let bridge = bridge(&source).unwrap();
            assert!(
                bridge.read && !bridge.write,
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
            PortDir::Output,
        );
        assert_eq!(expr.to_string(), "base_write_data__din[511:0]");
    }

    #[test]
    fn child_portargs_maps_peek_for_istream() {
        // Four i<17> lanes occupy 128 bits. The primary has another
        // 32 bits for the aligned marker, the peek exposes only data.
        let mut module = parse_module(
            "module child(\n\
             input wire ap_clk,\n\
             input wire [159:0] mem_read_data_s_dout,\n\
             input wire mem_read_data_s_empty_n,\n\
             output wire mem_read_data_s_read,\n\
             input wire [127:0] mem_read_data_peek_dout,\n\
             input wire mem_read_data_peek_empty_n,\n\
             output wire mem_read_data_peek_read\n\
             );\n\
             assign mem_read_data_s_read = ap_clk;\n\
             assign mem_read_data_peek_read = 1'b0;\n\
             endmodule",
        );
        for _ in 0..2 {
            let mut ports = Vec::new();
            let pins = ModulePorts::new(&module, None, None);
            let bridge =
                Bridge::from_fifo(&pins, "mem", 128, Some(("chan", "chan_offset", &mut ports)))
                    .unwrap()
                    .unwrap();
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
            assert_eq!(
                ports[0].connection.to_string(),
                "{32'b0, chan_read_data__dout}"
            );
            assert_eq!(ports[1].connection.to_string(), "chan_read_data__dout");
            assert!(bridge.read);
            module.ports.reverse();
        }
    }

    #[test]
    fn child_portargs_ties_off_ostream_peek_artifact() {
        let module = parse_module(
            "module child(\n\
             output wire [159:0] mem_write_data_s_din,\n\
             input wire mem_write_data_s_full_n,\n\
             output wire mem_write_data_s_write,\n\
             input wire [159:0] mem_write_data_peek\n\
             ); endmodule",
        );
        let mut ports = Vec::new();
        let pins = ModulePorts::new(&module, None, None);
        let bridge =
            Bridge::from_fifo(&pins, "mem", 128, Some(("chan", "chan_offset", &mut ports)))
                .unwrap()
                .unwrap();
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
        let mut mm = empty_module("top");
        bridge
            .instantiate(
                &mut mm.declarations(),
                "chan",
                "m_axi_chan",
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
            let bridge = bridge(&format!(
                "module child #(parameter REQUEST = 96) (\n\
                 output wire [63:0] mem_read_addr_peek_din,\n\
                 output wire [{msb}:0] mem_read_addr_s_din,\n\
                 output wire [{write_msb}:0] mem_write_addr_s_din,\n\
                 input wire [512:0] mem_read_data_s_dout\n\
                 ); endmodule",
            ))
            .unwrap();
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
        let mut bridge = Bridge::ring(true, 64, AXI_ADDR_WIDTH);
        for channel in WRITE {
            bridge.enable(channel, true, None);
        }
        let emitted = instantiate(&bridge, "m_axi_chan");
        emitted.assert_contains(&["chan_read_addr__din", "chan_read_data__dout"]);
        assert!(
            emitted.contains("wire [64:0] chan_write_data__din"),
            "write-data EoT bit must reach the child:\n{emitted}"
        );
    }

    #[test]
    fn build_bridge_instance_has_async_mmap_params() {
        let bridge = bridge(
            "module child(output mem_read_addr_s_write, output mem_read_data_s_read); endmodule",
        )
        .unwrap();
        let text = instantiate(&bridge, "__tapa_axi_chan_child");
        text.assert_contains(&["async_mmap"])
            .assert_excludes(&["ReqLenWidth"]);
        text.assert_contains(&[
            "DataWidth(512)",
            "BurstLenWidth(8)",
            "EnableReadChannel(1)",
            "EnableWriteChannel(0)",
            ".write_addr_din(64'd0)",
            ".write_data_din(512'd0)",
            "chan__m_axi",
            ".rst(bridge_reset)",
            ".m_axi_ARADDR(__tapa_axi_chan_child_ARADDR)",
            ".m_axi_AWADDR(m_axi_chan_AWADDR)",
            ".m_axi_ARLOCK()",
        ]);
        assert!(
            !text.contains("__tapa_axi_chan_child_ARLOCK"),
            "routed optional outputs must not create implicit wires:\n{text}"
        );
    }

    #[test]
    fn only_public_masters_need_private_bridge_wires() {
        assert_eq!(bridge_wires("m_axi_mem", "__tapa_"), "__tapa_bus_async_mem");
        assert_eq!(
            bridge_wires("bus_slave_mem_s0", "__tapa_"),
            "bus_slave_mem_s0"
        );
    }
}
