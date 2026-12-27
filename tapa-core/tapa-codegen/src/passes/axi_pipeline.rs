//! Direct M-AXI channel pipeline validation and RTL generation.

use tapa_ir::port::rtl_identifier;
use tapa_ir::{AxiChannel, FloorplanResult};
use tapa_rtl::builder::{Expr, PortArg};

use super::{add_wire, invalid_floorplan};
use crate::error::CodegenError;
use crate::rtl_state::DirectMmapInterface;
use tapa_ir::floorplan::AXI_PIPELINE_DEPTH;
use tapa_rtl::mutation::Declarations;

/// One direct M-AXI crossing. A co-located endpoint needs no pipeline.
/// Index routes and Body levels by the five AXI channels. Only enabled
/// channels of an async bridge get a pipeline.
#[derive(Debug)]
pub(super) struct AxiPipeline<'a> {
    interface: &'a DirectMmapInterface,
    bus: std::borrow::Cow<'a, str>,
    child_prefix: String,
    body_levels: [u32; 5],
}

impl<'a> AxiPipeline<'a> {
    pub(super) fn plan(
        interfaces: &'a [DirectMmapInterface],
        floorplan: &FloorplanResult,
        wire_prefix: &str,
        source: Option<&'a super::ModulePorts<'_>>,
    ) -> Result<Vec<Self>, CodegenError> {
        let routes = floorplan.axi_routes().map_err(invalid_floorplan)?.buses;
        for interface in interfaces {
            let endpoint = &interface.endpoint;
            let Some(region) = floorplan.regions.get(&endpoint.instance) else {
                return Err(invalid_floorplan(format!(
                    "{endpoint} has no instance placement"
                )));
            };
            if region.atomic_slot().is_none() {
                return Err(invalid_floorplan(format!(
                    "{endpoint} has non-atomic instance placement `{region}`"
                )));
            }
        }
        if routes.is_empty() {
            return Ok(Vec::new());
        }
        // Merge the sorted catalog with the routed endpoints before checking
        // channel coverage. A misspelled endpoint can leave another partial.
        let mut crossings: Vec<_> = interfaces.iter().collect();
        crossings.sort_unstable_by_key(|i| &i.endpoint);
        let mut keys = routes.keys().copied().peekable();
        crossings.retain(|i| keys.next_if(|&key| key == &i.endpoint).is_some());
        if let Some(endpoint) = keys.next() {
            return Err(invalid_floorplan(format!(
                "AXI route names unknown {endpoint}"
            )));
        }
        let mut pipelines = Vec::with_capacity(routes.len());
        for (interface, (_, paths)) in crossings.into_iter().zip(routes.into_values()) {
            let endpoint = &interface.endpoint;
            let mut missing = Vec::new();
            let mut body_levels = [0; 5];
            for (channel, width) in interface.channel_widths.channels() {
                let i = channel as usize;
                match (width, paths[i]) {
                    (0, None) => {}
                    (0, Some(_)) => {
                        return Err(invalid_floorplan(format!(
                            "{endpoint} has a route for disabled {channel:?} channel"
                        )))
                    }
                    (_, None) => missing.push(format!("{channel:?}")),
                    (_, Some(route)) => {
                        body_levels[i] = super::handshake_level(route, AXI_PIPELINE_DEPTH, || {
                            format!("{endpoint} {channel:?}")
                        })?;
                    }
                }
            }
            if !missing.is_empty() {
                let missing = missing.join(", ");
                return Err(invalid_floorplan(format!(
                    "{endpoint} has a partial AXI route set; missing {missing}"
                )));
            }
            let bus = super::ModulePorts::memory(source, &endpoint.top_port);
            pipelines.push(Self {
                child_prefix: [wire_prefix, "bus_pipe_", &rtl_identifier(&bus), "_child"].concat(),
                bus,
                interface,
                body_levels,
            });
        }
        Ok(pipelines)
    }

    /// The direct catalog maps each top port to exactly one child interface.
    pub(super) fn child_wire(&self) -> (&str, &str) {
        (&self.interface.endpoint.top_port, &self.child_prefix)
    }

    pub(super) fn instantiate(&self, module: &mut Declarations<'_>) -> Result<(), CodegenError> {
        let top = super::m_axi::wire_prefix(&self.bus);
        for (channel, width) in self.interface.channel_widths.enabled_channels() {
            self.add_channel(module, &top, channel, width)?;
        }
        Ok(())
    }

    fn add_channel(
        &self,
        module: &mut Declarations<'_>,
        top_prefix: &str,
        channel: AxiChannel,
        channel_width: u32,
    ) -> Result<(), CodegenError> {
        let interface = self.interface;
        let child_prefix = self.child_prefix.as_str();
        let info = super::m_axi::channel_info(channel);
        // Declare child wires and pack the two buses in a single protocol order.
        let mut child = Vec::new();
        let mut top = Vec::new();
        for pin in info.compact_ports() {
            let width = pin.width(
                interface.data_width,
                interface.addr_width,
                interface.id_width,
            );
            let suffix = pin.suffix;
            let wire = [child_prefix, suffix].concat();
            if suffix != info.valid && suffix != info.ready {
                child.push(Expr::ident(&wire));
                top.push(Expr::ident([top_prefix, suffix].concat()));
            }
            add_wire(module, wire, width)?;
        }
        let (source_prefix, destination_prefix, din, dout) = if channel.flows_to_memory() {
            (child_prefix, top_prefix, child, top)
        } else {
            (top_prefix, child_prefix, top, child)
        };
        let name = channel.pipeline_instance_name(&self.bus);
        // Catalog widths include one bit each for VALID and READY.
        let body = self.body_levels[channel as usize];
        let mut pipeline = super::pipeline(name, channel_width - 2, AXI_PIPELINE_DEPTH, body);
        pipeline.ports.extend([
            PortArg::signal("if_full_n", [source_prefix, info.ready].concat()),
            PortArg::new("if_write_ce", Expr::lit("1'b1")),
            PortArg::signal("if_write", [source_prefix, info.valid].concat()),
            PortArg::new("if_din", Expr::concat(din)),
            PortArg::signal("if_empty_n", [destination_prefix, info.valid].concat()),
            PortArg::new("if_read_ce", Expr::lit("1'b1")),
            PortArg::signal("if_read", [destination_prefix, info.ready].concat()),
            PortArg::new("if_dout", Expr::concat(dout)),
        ]);
        module.add_instance(pipeline);
        Ok(())
    }
}
