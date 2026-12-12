//! Async mmap bridge wiring.
//!
//! Lower HLS tasks expose `tapa::async_mmap` as FIFO-style channels
//! (`mem_read_addr_s_din`, `mem_read_data_s_dout`, etc.).  Parent tasks
//! connect those channels to the shared AXI fabric through `async_mmap`.

use std::collections::BTreeSet;

use tapa_ir::ArgCategory;
use tapa_ir::AxiChannel::{self, ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};
use tapa_protocol::{
    m_axi_compact_suffixes, stream_port_direction, PortDir, AXI_ADDR_WIDTH, AXI_ID_WIDTH,
    HANDSHAKE_CLK, ISTREAM_SUFFIXES, M_AXI_PREFIX, OSTREAM_SUFFIXES, STREAM_DATA_SUFFIXES,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::VerilogModule;

use crate::rtl_state::routing_id_bits;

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

fn suffixes(channel: AxiChannel) -> &'static [&'static str] {
    if channel.flows_to_memory() {
        OSTREAM_SUFFIXES
    } else {
        ISTREAM_SUFFIXES
    }
}

fn signal_name(base: &str, channel: AxiChannel, suffix: &str) -> String {
    let suffix = suffix.trim_start_matches('_');
    format!(
        "{}_{}__{suffix}",
        sanitize_array_name(base),
        fifo_tag(channel)
    )
}

/// The bridge and its user have opposite FIFO port directions.
fn fifo_portargs(mut connect: impl FnMut(AxiChannel, &str) -> Expr) -> Vec<PortArg> {
    let mut ports = Vec::new();
    for channel in fifo_channels() {
        for &suffix in suffixes(channel) {
            ports.push(PortArg::new(
                format!("{}{suffix}", fifo_tag(channel)),
                connect(channel, suffix),
            ));
        }
    }
    ports
}

pub fn bridge_base_from_m_axi_prefix(prefix: &str) -> &str {
    prefix.strip_prefix(M_AXI_PREFIX).unwrap_or(prefix)
}

/// A peek pin shares the main channel's prefix and suffix. Distinguish
/// the two before picking a port, regardless of HLS declaration order.
fn primary_pins<'a>(
    module: &'a VerilogModule,
    prefix: &'a str,
    suffix: &'a str,
) -> impl Iterator<Item = &'a tapa_rtl::port::Port> {
    module.ports.iter().filter(move |port| {
        port.name
            .strip_prefix(prefix)
            .is_some_and(|tail| !tail.starts_with("_peek") && tail.ends_with(suffix))
    })
}

/// The channels present on a FIFO-style child interface.
fn active_channels(child_rtl: &VerilogModule, child_port: &str) -> BTreeSet<AxiChannel> {
    fifo_channels()
        .filter(|&channel| {
            let prefix = format!("{child_port}_{}", fifo_tag(channel));
            suffixes(channel)
                .iter()
                .chain(std::iter::once(&"_offset"))
                .any(|suffix| child_rtl.find_port_by_affixes(&prefix, suffix).is_some())
        })
        .collect()
}

/// Bits of one address request of a FIFO-style async mmap: an element
/// address, or `{count, address}` when the task's TAPA headers issue bursts.
/// Read from the child's own ports, so RTL built before bursts keeps
/// one-address requests.
fn request_width(child_rtl: &VerilogModule, child_port: &str) -> u32 {
    [ReadAddress, WriteAddress]
        .into_iter()
        .filter_map(|channel| {
            child_rtl
                .find_port_by_affixes(&format!("{child_port}_{}", fifo_tag(channel)), "_din")
                .and_then(|pin| pin.bit_width_with_parameters(&child_rtl.parameters))
        })
        .max()
        .unwrap_or(AXI_ADDR_WIDTH)
}

/// Conservatively determine which AXI halves a FIFO-style async mmap uses.
///
/// Vitis HLS can retain every async FIFO port even when one direction is
/// unused. A direction is disabled only when every present activity output in
/// that group is an unconditional continuous assignment to zero. Missing or
/// otherwise ambiguous activity outputs keep a present group enabled.
fn enabled_axi_directions(
    child_rtl: &VerilogModule,
    child_port: &str,
    channels: &BTreeSet<AxiChannel>,
) -> EnabledAxiDirections {
    let zero_driven = child_rtl.unconditionally_zero_driven_names();
    let group_enabled = |group: &[AxiChannel]| {
        group.iter().any(|&channel| {
            if !channels.contains(&channel) {
                return false;
            }
            let prefix = format!("{child_port}_{}", fifo_tag(channel));
            let activity = if channel.flows_to_memory() {
                "_write"
            } else {
                "_read"
            };
            let mut outputs = primary_pins(child_rtl, &prefix, activity).peekable();
            outputs.peek().is_none() || outputs.any(|port| !zero_driven.contains(&port.name))
        })
    };

    EnabledAxiDirections {
        read: group_enabled(&READ),
        write: group_enabled(&WRITE),
    }
}

/// Floorplanning and child wiring must agree on which interface owns the
/// bus, even if synthesis retains FIFO pins alongside a direct interface.
pub enum MmapPins<'a> {
    /// The offset selects a full compact bundle.
    Direct(String),
    /// An async child without an offset connects only declared AXI pins.
    Partial(&'a VerilogModule),
    Fifo,
}

impl<'a> MmapPins<'a> {
    pub(crate) fn resolve(
        module: Option<&'a VerilogModule>,
        port: &str,
        category: ArgCategory,
    ) -> Self {
        match tapa_protocol::direct_offset_port(port, |pin| {
            module.is_some_and(|m| m.find_port(pin).is_some())
        }) {
            Ok(pin) => Self::Direct(pin),
            Err([fallback, _]) if category == ArgCategory::Mmap => Self::Direct(fallback),
            Err(_) => module
                .filter(|m| {
                    m_axi_compact_suffixes().any(|suffix| {
                        m.find_port(&format!("{M_AXI_PREFIX}{port}{suffix}"))
                            .is_some()
                    })
                })
                .map_or(Self::Fifo, Self::Partial),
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

pub fn child_portargs(
    child_rtl: &VerilogModule,
    child_port: &str,
    bridge_base: &str,
    offset_signal: &str,
) -> Vec<PortArg> {
    let mut ports = Vec::new();
    for channel in fifo_channels() {
        let prefix = format!("{child_port}_{}", fifo_tag(channel));
        let peek = format!("{prefix}_peek");
        for &suffix in suffixes(channel) {
            let mut bind = |port: &tapa_rtl::port::Port| {
                ports.push(PortArg::new(
                    port.name.clone(),
                    child_connection_expr(bridge_base, channel, suffix),
                ));
            };
            if let Some(port) = primary_pins(child_rtl, &prefix, suffix).next() {
                bind(port);
            }
            if matches!(suffix, "_dout" | "_empty_n") {
                if let Some(port) = child_rtl.find_port_by_affixes(&peek, suffix) {
                    bind(port);
                }
            }
        }
        // The unified HLS stream type leaves an input-only peek member on
        // output channels. It has no protocol role for an ostream, but Vitis
        // retains it on some async-mmap channels, so drive the artifact.
        if channel.flows_to_memory() {
            if let Some(port) = child_rtl.find_port(&peek) {
                ports.push(PortArg::new(port.name.clone(), Expr::lit("'d0")));
            }
        }
        if matches!(channel, ReadAddress | WriteAddress) {
            if let Some(port) = child_rtl.find_port_by_affixes(&prefix, "_offset") {
                ports.push(PortArg::new(port.name.clone(), Expr::ident(offset_signal)));
            }
        }
    }
    ports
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
    pub(crate) fn from_fifo(module: &VerilogModule, port: &str, data_width: u32) -> Option<Self> {
        let channels = active_channels(module, port);
        if channels.is_empty() {
            return None;
        }
        Some(Self {
            enabled: enabled_axi_directions(module, port, &channels),
            channels,
            data_width,
            request_width: request_width(module, port),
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
        fifo_portargs(|channel, suffix| {
            if self.channels.contains(&channel) {
                Expr::ident(signal_name(base, channel, suffix))
            } else if stream_port_direction(suffix) == Some(PortDir::Input) {
                Expr::lit("'d0")
            } else {
                Expr::lit("")
            }
        })
    }

    pub(super) fn add_signals(&self, module: &mut MutableModule, base: &str) {
        for &channel in &self.channels {
            let width = match channel {
                ReadAddress | WriteAddress => self.request_width,
                ReadData => self.data_width,
                // The child's write-data stream carries EoT in the MSB.
                WriteData => tapa_protocol::stream_data_wire_width(self.data_width)
                    .expect("byte-aligned width fits the EoT bit"),
                WriteResponse => 8,
            };
            for &suffix in suffixes(channel) {
                let bits = if STREAM_DATA_SUFFIXES.contains(&suffix) {
                    width
                } else {
                    1
                };
                let name = signal_name(base, channel, suffix);
                let _ = module.add_signal(super::width_wire(&name, bits));
            }
        }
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
        let mut params = [
            ("DataWidth", data_width),
            ("DataWidthBytesLog", routing_id_bits(data_width / 8)),
            ("AddrWidth", AXI_ADDR_WIDTH),
            ("WaitTimeWidth", 2),
            ("MaxWaitTime", 3),
            ("BurstLenWidth", 8),
            ("MaxBurstLen", max_burst_len),
            ("EnableReadChannel", u32::from(self.enabled.read)),
            ("EnableWriteChannel", u32::from(self.enabled.write)),
        ]
        .into_iter()
        .map(|(name, value)| ParamArg::new(name, Expr::int(u64::from(value))))
        .collect::<Vec<_>>();
        if request_width > AXI_ADDR_WIDTH {
            params.push(ParamArg::new(
                "ReqLenWidth",
                Expr::int(u64::from(request_width - AXI_ADDR_WIDTH)),
            ));
        }

        let mut ports = vec![
            PortArg::new("clk", Expr::ident(HANDSHAKE_CLK)),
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

        ports.extend(fifo_portargs(|channel, suffix| {
            if self.channels.contains(&channel) {
                bridge_connection_expr(bridge_base, channel, suffix, data_width)
            } else {
                match suffix {
                    "_read" | "_write" => Expr::lit("1'b0"),
                    "_din" => Expr::lit("'d0"),
                    _ => Expr::lit(""),
                }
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
        let tags = active_channels(&module, "mem");
        assert!(tags.contains(&ReadAddress));
        assert!(tags.contains(&ReadData));
        assert!(tags.contains(&WriteAddress));
        assert!(tags.contains(&WriteData));
        assert!(tags.contains(&WriteResponse));
    }

    #[test]
    fn active_channels_empty_when_no_ports() {
        let module = VerilogModule::parse("module child(input wire ap_clk); endmodule").unwrap();
        let tags = active_channels(&module, "mem");
        assert!(tags.is_empty());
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
        let tags = active_channels(&module, "mem");

        assert_eq!(
            enabled_axi_directions(&module, "mem", &tags),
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
        let tags = active_channels(&module, "mem");

        assert!(enabled_axi_directions(&module, "mem", &tags).read);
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
            let tags = active_channels(&module, "mem");
            assert!(
                enabled_axi_directions(&module, "mem", &tags).read,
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
            let ports = child_portargs(&module, "mem", "chan", "chan_offset");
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
            assert!(enabled_axi_directions(&module, "mem", &active_channels(&module, "mem")).read);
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
        let ports = child_portargs(&module, "mem", "chan", "chan_offset");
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
            let bridge = Bridge::from_fifo(&module, "mem", 512).unwrap();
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
        bridge.add_signals(&mut mm, "chan");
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
        let bridge = Bridge::from_fifo(&module, "mem", 512).unwrap();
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
