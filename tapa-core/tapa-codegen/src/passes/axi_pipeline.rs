//! Direct M-AXI channel pipeline validation and RTL generation.

use std::collections::BTreeMap;
use std::fmt;

use tapa_ir::port::rtl_identifier;
use tapa_ir::{AxiChannel, AxiEndpoint, FloorplanResult, MemoryBank, RoutedChannel};
use tapa_rtl::builder::{Expr, PortArg};

use super::{add_wire, invalid_floorplan, route_endpoints, Slot};
use crate::error::CodegenError;
use crate::rtl_state::DirectMmapInterface;
use tapa_ir::floorplan::{slot_tag, AXI_PIPELINE_DEPTH};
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
        // Each catalog entry owns a distinct top-level memory port.
        let mut expected = BTreeMap::new();
        for interface in interfaces {
            expected.insert(&interface.endpoint, (interface, None));
        }

        for route in &floorplan.routes {
            let RoutedChannel::Axi {
                endpoint,
                bank,
                channel,
            } = &route.channel
            else {
                continue;
            };
            let name = display_endpoint(endpoint);
            let Some((interface, routes)) = expected.get_mut(endpoint) else {
                return Err(invalid_floorplan(format!("AXI route names unknown {name}")));
            };
            if interface.channel_widths.physical_width(*channel) == 0 {
                return Err(invalid_floorplan(format!(
                    "{name} has a route for disabled {channel:?} channel"
                )));
            }
            let slots = routes.get_or_insert_with(|| Box::new([None; 5]));
            if slots[*channel as usize].replace((*bank, route)).is_some() {
                return Err(invalid_floorplan(format!(
                    "{name} has more than one {channel:?} route"
                )));
            }
        }

        // Preserve endpoint order for emission and channel order within each endpoint.
        let mut pipelines = Vec::new();
        for (endpoint, (interface, routes)) in expected {
            let child = endpoint_slot(endpoint, floorplan)?;
            let Some(routes) = routes else {
                continue;
            };
            let enabled = || interface.channel_widths.enabled_channels();
            let missing = enabled()
                .filter(|(channel, _)| routes[*channel as usize].is_none())
                .map(|(channel, _)| format!("{channel:?}"))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                let missing = missing.join(", ");
                return Err(invalid_floorplan(format!(
                    "{} has a partial AXI route set; missing {missing}",
                    display_endpoint(endpoint),
                )));
            }

            let mut common = None;
            let mut body_levels = [0; 5];
            for (channel, _) in enabled() {
                let slot = channel as usize;
                let (bank, route) = routes[slot].expect("checked all enabled channels");
                validate_channel_route(endpoint, channel, bank, &route.route, child, &mut common)?;
                body_levels[slot] = super::handshake_level(route, AXI_PIPELINE_DEPTH, || {
                    format!("{} {channel:?}", display_endpoint(endpoint))
                })?;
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

fn endpoint_slot(
    endpoint: &AxiEndpoint,
    floorplan: &FloorplanResult,
) -> Result<Slot, CodegenError> {
    let name = display_endpoint(endpoint);
    let child_region = floorplan
        .regions
        .get(&endpoint.instance)
        .ok_or_else(|| invalid_floorplan(format!("{name} has no instance placement")))?;
    child_region.atomic_slot().ok_or_else(|| {
        invalid_floorplan(format!(
            "{name} has non-atomic instance placement `{child_region}`"
        ))
    })
}

fn validate_channel_route(
    endpoint: &AxiEndpoint,
    channel: AxiChannel,
    bank: MemoryBank,
    path: &[Slot],
    child_slot: Slot,
    common_bank: &mut Option<(MemoryBank, Slot)>,
) -> Result<(), CodegenError> {
    let name = display_endpoint(endpoint);
    let describe = || format!("{name} {channel:?}");
    let (source, destination) = route_endpoints(path, describe)?;
    let (child_end, bank_slot, position) = if channel.flows_to_memory() {
        (source, destination, "start")
    } else {
        (destination, source, "end")
    };
    if child_end != child_slot {
        return Err(invalid_floorplan(format!(
            "{} route must {position} at child slot {}, got {}",
            describe(),
            slot_tag(child_slot),
            slot_tag(child_end),
        )));
    }
    if bank_slot == child_slot {
        return Err(invalid_floorplan(format!(
            "{} has a route even though both endpoints are in {}",
            describe(),
            slot_tag(child_slot),
        )));
    }

    let (expected, expected_slot) = *common_bank.get_or_insert((bank, bank_slot));
    if expected != bank {
        return Err(invalid_floorplan(format!(
            "{name} routes channels to both {expected} and {bank}"
        )));
    }
    if expected_slot != bank_slot {
        return Err(invalid_floorplan(format!(
            "{name} routes channels to different bank-side slots ({}, {})",
            slot_tag(expected_slot),
            slot_tag(bank_slot),
        )));
    }
    Ok(())
}

fn display_endpoint(endpoint: &AxiEndpoint) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        write!(
            f,
            "direct M-AXI endpoint `{}.{}` (top port `{}`)",
            endpoint.instance, endpoint.port, endpoint.top_port,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use AxiChannel::{ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};

    const CHILD: Slot = (1, 0);
    const BANK_SIDE: Slot = (0, 0);
    const BANK: MemoryBank = MemoryBank::Hbm { index: 0 };

    fn check(
        channel: AxiChannel,
        bank: MemoryBank,
        path: &[Slot],
        common: &mut Option<(MemoryBank, Slot)>,
    ) -> Result<(), CodegenError> {
        let endpoint = AxiEndpoint {
            instance: "worker_0".to_owned(),
            port: "mem".to_owned(),
            top_port: "m_axi_mem".to_owned(),
        };
        validate_channel_route(&endpoint, channel, bank, path, CHILD, common)
    }

    #[test]
    fn channels_reach_one_bank_in_their_protocol_direction() {
        // Keep the expected directions independent of flows_to_memory().
        let mut common = None;
        for (channel, from, to, position) in [
            (ReadAddress, CHILD, BANK_SIDE, "must start at child slot"),
            (WriteAddress, CHILD, BANK_SIDE, "must start at child slot"),
            (WriteData, CHILD, BANK_SIDE, "must start at child slot"),
            (ReadData, BANK_SIDE, CHILD, "must end at child slot"),
            (WriteResponse, BANK_SIDE, CHILD, "must end at child slot"),
        ] {
            check(channel, BANK, &[from, to], &mut None).unwrap();
            check(channel, BANK, &[from, to], &mut common).unwrap();
            let error = check(channel, BANK, &[to, from], &mut None).expect_err("mirrored route");
            assert!(error.to_string().contains(position), "{channel:?}: {error}");
        }
        assert_eq!(common, Some((BANK, BANK_SIDE)));
    }

    #[test]
    fn co_located_endpoints_have_no_route() {
        for (path, reason) in [
            (&[CHILD][..], "must cross at least two slots"),
            (&[CHILD, CHILD], "both endpoints are in"),
        ] {
            let error = check(ReadAddress, BANK, path, &mut None).unwrap_err();
            assert!(error.to_string().contains(reason), "{path:?}: {error}");
        }
    }

    #[test]
    fn channels_must_agree_on_both_bank_and_slot() {
        for (bank, slot, reason) in [
            (
                MemoryBank::Hbm { index: 1 },
                BANK_SIDE,
                "routes channels to both",
            ),
            (BANK, (2, 2), "different bank-side slots"),
        ] {
            let mut common = None;
            check(ReadAddress, BANK, &[CHILD, BANK_SIDE], &mut common).unwrap();
            let error = check(ReadData, bank, &[slot, CHILD], &mut common).unwrap_err();
            assert!(
                error.to_string().contains(reason),
                "{bank} {slot:?}: {error}"
            );
        }
    }
}
