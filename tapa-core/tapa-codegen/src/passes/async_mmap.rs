//! Async mmap bridge wiring.
//!
//! Lower HLS tasks expose `tapa::async_mmap` as FIFO-style channels
//! (`mem_read_addr_s_din`, `mem_read_data_s_dout`, etc.).  Parent tasks
//! connect those channels to the shared AXI fabric through `async_mmap`.

use std::collections::{BTreeSet, HashMap, HashSet};

use tapa_ir::ArgCategory;
use tapa_ir::AxiChannel::{self, ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};
use tapa_protocol::{
    stream_ports, PortDir, StreamPort, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK, M_AXI_PREFIX,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;

use crate::rtl_state::routing_id_bits;
use crate::state::ModulePorts;

const READ: [AxiChannel; 2] = [ReadAddress, ReadData];
const WRITE: [AxiChannel; 3] = [WriteAddress, WriteData, WriteResponse];

/// FIFO-side order shared with port-only custom RTL shells.
pub fn fifo_channels() -> impl Iterator<Item = AxiChannel> {
    READ.into_iter().chain(WRITE)
}

pub fn fifo_tag(channel: AxiChannel) -> &'static str {
    match channel {
        ReadAddress => "read_addr",
        ReadData => "read_data",
        WriteAddress => "write_addr",
        WriteData => "write_data",
        WriteResponse => "write_resp",
    }
}

pub type FifoMembers<'a> = HashMap<&'a str, Vec<(AxiChannel, &'a str, &'a tapa_rtl::port::Port)>>;

/// Group FIFO pins in declaration order once per module. The longest
/// declared memory prefix wins. Keep matching undeclared prefixes for
/// custom modules without a complete task signature.
pub fn fifo_members<'a>(child: &ModulePorts<'a>) -> FifoMembers<'a> {
    let ports = child.task.into_iter().flat_map(|task| &task.ports);
    let streams = ports.clone().any(|p| p.cat.is_stream());
    let declared: HashSet<_> = ports
        .filter(|p| p.cat == ArgCategory::AsyncMmap)
        .map(|p| sanitize_array_name(&p.name))
        .collect();
    let mut members = FifoMembers::new();
    for pin in child.bus_ports() {
        for (i, _) in pin.name.rmatch_indices('_') {
            let base = &pin.name[..i];
            let member = &pin.name[i + 1..];
            let Some((channel, tail)) =
                fifo_channels().find_map(|c| member.strip_prefix(fifo_tag(c)).map(|t| (c, t)))
            else {
                continue;
            };
            let writes = channel.flows_to_memory();
            if !streams
                || !stream_ports(writes).iter().any(|p| {
                    tail.ends_with(p.suffix) && child.is_stream_pin(&pin.name, p.suffix, writes)
                })
            {
                members.entry(base).or_default().push((channel, tail, pin));
            }
            if declared.contains(base) {
                break;
            }
        }
    }
    members
}

/// AXI directions that survive synthesis in one FIFO-style async mmap leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

fn signal_name(base: &str, channel: AxiChannel, suffix: &str) -> String {
    format!(
        "{}_{}_{suffix}",
        sanitize_array_name(base),
        fifo_tag(channel)
    )
}

/// The bridge and its user have opposite FIFO port directions.
fn fifo_portargs(mut connect: impl FnMut(AxiChannel, &StreamPort) -> Expr) -> Vec<PortArg> {
    let mut ports = Vec::new();
    for channel in fifo_channels() {
        for pin in stream_ports(channel.flows_to_memory()) {
            ports.push(PortArg::new(
                format!("{}{}", fifo_tag(channel), pin.suffix),
                connect(channel, pin),
            ));
        }
    }
    ports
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
    pub(crate) fn resolve(
        child: Option<&ModulePorts<'_>>,
        port: &str,
        category: ArgCategory,
    ) -> Self {
        let logical = port;
        let port = child.map_or(port, |child| child.pins.memory(port));
        let fallback = match tapa_protocol::direct_offset_port(port, |pin| {
            child.is_some_and(|child| child.bus_pin(pin).is_some())
        }) {
            Ok(pin) => return Self::Direct(pin),
            Err([fallback, _]) => fallback,
        };
        // An upper PL shell may have escaped an address owned by a scalar.
        if let Some(pin) = child.and_then(|child| child.address_pin(port)) {
            return Self::Direct(pin.name.clone());
        }
        let alias = || {
            child.and_then(|child| {
                child
                    .pins
                    .memory_offset(logical)
                    .or_else(|| child.pins.renamed_input(port))
            })
        };
        if category == ArgCategory::Mmap {
            return Self::Direct(alias().map_or(fallback, str::to_owned));
        }
        let pins: Vec<_> = child
            .into_iter()
            .flat_map(|child| super::m_axi::declared_axi(child, &format!("{M_AXI_PREFIX}{port}")))
            .filter_map(|(entry, pin)| pin.map(|_| entry))
            .collect();
        if pins.is_empty() {
            Self::Fifo
        } else {
            alias().map_or(Self::Partial(pins), |name| Self::Direct(name.to_owned()))
        }
    }
}

fn child_connection_expr(base: &str, channel: AxiChannel, suffix: &str) -> Expr {
    let signal = Expr::ident(signal_name(base, channel, suffix));
    if suffix == "_dout" {
        Expr::concat(vec![Expr::lit("1'b0"), signal])
    } else {
        signal
    }
}

fn bridge_connection_expr(base: &str, channel: AxiChannel, suffix: &str, data_width: u32) -> Expr {
    let signal = Expr::ident(signal_name(base, channel, suffix));
    if channel == WriteData && suffix == "_din" {
        Expr::range(
            signal,
            Expr::int(u64::from(data_width.saturating_sub(1))),
            Expr::int(0),
        )
    } else {
        signal
    }
}

/// Emit child connections in protocol order as the bridge discovers them.
pub(super) fn connect_child(
    module: &ModulePorts<'_>,
    port: &str,
    base: &str,
    offset: &str,
    data_width: u32,
    args: &mut Vec<PortArg>,
) -> Option<Bridge> {
    Bridge::inspect_fifo(module, port, data_width, |pin, channel, suffix| {
        let signal = match suffix {
            "_peek" => Expr::lit("'d0"),
            "_offset" => Expr::ident(offset),
            _ => child_connection_expr(base, channel, suffix),
        };
        args.push(PortArg::new(pin, signal));
    })
}

/// Present FIFO pins and enabled AXI halves are separate facts. HLS can
/// retain the pins for a disabled half with all its activity tied low.
pub struct Bridge {
    channels: BTreeSet<AxiChannel>,
    pub(crate) enabled: EnabledAxiDirections,
    data_width: u32,
    request_width: u32,
    connect_optional_axi_ports: bool,
}

impl Bridge {
    pub(crate) fn from_fifo(module: &ModulePorts<'_>, port: &str, data_width: u32) -> Option<Self> {
        Self::inspect_fifo(module, port, data_width, |_, _, _| {})
    }

    /// Resolve the pins of each FIFO once for channel presence, pruning,
    /// request width and wiring. A disabled half can still have child pins.
    fn inspect_fifo(
        child: &ModulePorts<'_>,
        port: &str,
        data_width: u32,
        mut connect: impl FnMut(&str, AxiChannel, &str),
    ) -> Option<Self> {
        let mut channels = BTreeSet::new();
        let mut enabled = EnabledAxiDirections {
            read: false,
            write: false,
        };
        let mut request_width = None;
        let members = child.async_fifos.get(port)?;
        for channel in fifo_channels() {
            let writes = channel.flows_to_memory();
            let pins = members
                .iter()
                .filter_map(|&(owner, tail, pin)| (owner == channel).then_some((tail, pin)));
            let matching =
                |suffix: &'static str| pins.clone().filter(move |(tail, _)| tail.ends_with(suffix));
            let address = matches!(channel, ReadAddress | WriteAddress);
            let mut live = true;
            for pin in stream_ports(writes) {
                let suffix = pin.suffix;
                let Some((_, first)) = matching(suffix).next() else {
                    continue;
                };
                channels.insert(channel);
                // A burst request carries {count, address}. Older HLS
                // modules use a single address instead.
                if address && pin.is_data {
                    request_width = request_width
                        .max(first.bit_width_with_parameters(&child.module.parameters));
                }
                // Peek pins share the primary pin's prefix and suffix.
                // Keep both in protocol order regardless of HLS order.
                let mut primary = matching(suffix)
                    .filter(|(tail, _)| !tail.starts_with("_peek"))
                    .peekable();
                if let Some((_, port)) = primary.peek() {
                    connect(&port.name, channel, suffix);
                    // Prune only when every activity output is proven zero.
                    // A missing or ambiguous activity pin keeps this group live.
                    if !pin.is_data && pin.direction == PortDir::Output {
                        let zero = child.module.unconditionally_zero_driven_names();
                        live = primary.any(|(_, pin)| !zero.contains(&pin.name));
                    }
                }
                if !writes && pin.direction == PortDir::Input {
                    if let Some((_, pin)) =
                        matching(suffix).find(|(tail, _)| tail.starts_with("_peek"))
                    {
                        connect(&pin.name, channel, suffix);
                    }
                }
            }
            // Some output channels retain the unified stream's unused peek member.
            if writes {
                if let Some((_, pin)) = pins.clone().find(|(tail, _)| *tail == "_peek") {
                    connect(&pin.name, channel, "_peek");
                }
            }
            if let Some((_, pin)) = matching("_offset").next() {
                channels.insert(channel);
                if address {
                    connect(&pin.name, channel, "_offset");
                }
            }
            if channels.contains(&channel) && live {
                if READ.contains(&channel) {
                    enabled.read = true;
                } else {
                    enabled.write = true;
                }
            }
        }

        (!channels.is_empty()).then_some(Self {
            channels,
            enabled,
            data_width,
            request_width: request_width.unwrap_or(AXI_ADDR_WIDTH),
            // The M-AXI pass drives optional address outputs on child buses.
            connect_optional_axi_ports: false,
        })
    }

    pub(super) fn ring(read: bool, data_width: u32, request_width: u32) -> Self {
        Self {
            channels: if read { READ.into() } else { WRITE.into() },
            enabled: EnabledAxiDirections { read, write: !read },
            data_width,
            request_width,
            connect_optional_axi_ports: true,
        }
    }

    pub(super) fn user_portargs(&self, base: &str) -> Vec<PortArg> {
        fifo_portargs(|channel, pin| {
            if self.channels.contains(&channel) {
                Expr::ident(signal_name(base, channel, pin.suffix))
            } else if pin.direction == PortDir::Input {
                Expr::lit("'d0")
            } else {
                Expr::lit("")
            }
        })
    }

    pub(super) fn add_signals(
        &self,
        module: &mut MutableModule,
        base: &str,
    ) -> Result<(), tapa_rtl::BuilderError> {
        for &channel in &self.channels {
            let width = match channel {
                ReadAddress | WriteAddress => self.request_width,
                ReadData => self.data_width,
                // The child's write-data stream carries EoT in the MSB.
                WriteData => tapa_protocol::stream_data_wire_width(self.data_width)
                    .expect("byte-aligned width fits the EoT bit"),
                WriteResponse => 8,
            };
            for (wire, bits) in super::fifos::stream_wires(
                &signal_name(base, channel, ""),
                width,
                stream_ports(channel.flows_to_memory()),
            ) {
                module.require_wire(wire, bits)?;
            }
        }
        Ok(())
    }

    pub(super) fn instance(
        &self,
        bridge_base: &str,
        instance_name: &str,
        active_m_axi_prefix: &str,
        inactive_m_axi_prefix: &str,
        wire_id_width: u32,
        reset: Expr,
    ) -> ModuleInstance {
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
                active_m_axi_prefix
            } else {
                inactive_m_axi_prefix
            };
            for port in super::m_axi::channel_info(channel).ports {
                let connection = if port.is_compact || self.connect_optional_axi_ports {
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
            if self.channels.contains(&channel) {
                bridge_connection_expr(bridge_base, channel, pin.suffix, data_width)
            } else {
                super::idle_stream_pin(pin, PortDir::Output)
            }
        }));
        ModuleInstance::new("async_mmap", instance_name)
            .with_params(params)
            .with_ports(ports)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapa_rtl::VerilogModule;

    fn bridge(module: &VerilogModule) -> Option<Bridge> {
        Bridge::from_fifo(&ModulePorts::new(module, None, None), "mem", 512)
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
        let tags = bridge(&module).unwrap().channels;
        assert!(tags.contains(&ReadAddress));
        assert!(tags.contains(&ReadData));
        assert!(tags.contains(&WriteAddress));
        assert!(tags.contains(&WriteData));
        assert!(tags.contains(&WriteResponse));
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
                 output wire mem_read_data_s_read\n\
                 );\n{body}\nendmodule"
            );
            let module = VerilogModule::parse(&source).unwrap();
            assert!(
                bridge(&module).unwrap().enabled.read,
                "ambiguous activity must keep reads enabled:\n{source}"
            );
        }
    }

    #[test]
    fn child_connection_expr_prepends_eot_for_data() {
        let expr = child_connection_expr("base", ReadData, "_dout");
        let text = expr.to_string();
        assert!(text.contains("1'b0"), "expected EOT prepend, got: {text}");
        assert!(text.contains("base_read_data__dout"), "got: {text}");
    }

    #[test]
    fn child_connection_expr_no_eot_for_addr() {
        let expr = child_connection_expr("base", ReadAddress, "_din");
        let text = expr.to_string();
        assert_eq!(text, "base_read_addr__din");
    }

    #[test]
    fn bridge_discards_write_data_eot_explicitly() {
        let expr = bridge_connection_expr("base", WriteData, "_din", 512);
        assert_eq!(expr.to_string(), "base_write_data__din[511:0]");
    }

    #[test]
    fn child_portargs_maps_peek_for_istream() {
        let mut module = VerilogModule::parse(
            "module child(\n\
             input wire ap_clk,\n\
             input wire [63:0] mem_read_data_s_dout,\n\
             input wire mem_read_data_s_empty_n,\n\
             output wire mem_read_data_s_read,\n\
             input wire [63:0] mem_read_data_peek_dout,\n\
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
                connect_child(&pins, "mem", "chan", "chan_offset", 512, &mut ports).unwrap();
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
            assert!(bridge.enabled.read);
            module.ports.reverse();
        }
    }

    #[test]
    fn child_portargs_ties_off_ostream_peek_artifact() {
        let module = VerilogModule::parse(
            "module child(\n\
             output wire [64:0] mem_write_data_s_din,\n\
             input wire mem_write_data_s_full_n,\n\
             output wire mem_write_data_s_write,\n\
             input wire [64:0] mem_write_data_peek\n\
             ); endmodule",
        )
        .unwrap();
        let mut ports = Vec::new();
        let pins = ModulePorts::new(&module, None, None);
        connect_child(&pins, "mem", "chan", "chan_offset", 512, &mut ports).unwrap();
        let peek = ports
            .iter()
            .find(|port| port.port_name == "mem_write_data_peek")
            .expect("output peek binding");
        assert_eq!(peek.connection.to_string(), "'d0");
    }

    #[test]
    fn a_burst_request_port_expands_in_the_bridge() {
        for msb in ["95", "REQUEST - 1"] {
            let module = VerilogModule::parse(&format!(
                "module child #(parameter REQUEST = 96) (\n\
                 output wire [{msb}:0] mem_read_addr_s_din,\n\
                 input wire [512:0] mem_read_data_s_dout\n\
                 ); endmodule",
            ))
            .unwrap();
            let bridge = bridge(&module).unwrap();
            assert_eq!(bridge.request_width, 96);
            let inst = bridge.instance(
                "chan",
                "chan__m_axi",
                "m_axi_chan",
                "m_axi_chan",
                AXI_ID_WIDTH,
                Expr::ident("bridge_reset"),
            );
            assert!(inst.to_string().contains("ReqLenWidth(32)"), "got:\n{inst}");
        }
    }

    #[test]
    fn add_bridge_signals_creates_wires() {
        let module = VerilogModule::parse("module top(); endmodule").unwrap();
        let mut mm = tapa_rtl::mutation::MutableModule::from_parsed(module);
        let bridge = Bridge {
            channels: [ReadAddress, ReadData, WriteData].into(),
            ..Bridge::ring(true, 64, AXI_ADDR_WIDTH)
        };
        bridge.add_signals(&mut mm, "chan").unwrap();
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
        let inst = bridge.instance(
            "chan",
            "chan__m_axi",
            "__tapa_axi_chan_child",
            "m_axi_chan",
            AXI_ID_WIDTH,
            Expr::ident("bridge_reset"),
        );
        let text = inst.to_string();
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
