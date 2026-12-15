//! Direct M-AXI channel pipeline validation and RTL generation.

use std::collections::BTreeMap;
use std::fmt;

use tapa_ir::{
    axi_pipeline_instance_name, AxiChannel, AxiEndpoint, FloorplanResult, MemoryBank,
    PipelineRoute, RoutedChannel,
};
use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::module::sanitize_identifier_name;

use super::{add_wire, invalid_floorplan, route_endpoints, Slot};
use crate::error::CodegenError;
use crate::rtl_state::DirectMmapInterface;
use tapa_ir::floorplan::{slot_tag, AXI_PIPELINE_DEPTH};
use tapa_rtl::mutation::Declarations;

type ChannelRoutes<'a> = BTreeMap<AxiChannel, (MemoryBank, &'a PipelineRoute)>;

/// One direct M-AXI crossing. A co-located endpoint needs no pipeline.
/// Each crossing has one route per enabled channel, including for an
/// async bridge with only a read or a write direction.
#[derive(Debug)]
pub(super) struct AxiPipeline<'a> {
    interface: &'a DirectMmapInterface,
    child_prefix: String,
    body_levels: Vec<(AxiChannel, u32)>,
}

impl<'a> AxiPipeline<'a> {
    pub(super) fn plan(
        interfaces: &'a [DirectMmapInterface],
        floorplan: &FloorplanResult,
        wire_prefix: &str,
    ) -> Result<Vec<Self>, CodegenError> {
        let mut expected = BTreeMap::new();
        for interface in interfaces {
            if expected
                .insert(&interface.endpoint, (interface, ChannelRoutes::new()))
                .is_some()
            {
                return Err(invalid_floorplan(format!(
                    "{} is cataloged more than once",
                    display_endpoint(&interface.endpoint),
                )));
            }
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
            if routes.insert(*channel, (*bank, route)).is_some() {
                return Err(invalid_floorplan(format!(
                    "{name} has more than one {channel:?} route"
                )));
            }
        }

        // Preserve endpoint order for emission and channel order within each endpoint.
        let mut routed = Vec::new();
        for (endpoint, (interface, channel_routes)) in expected {
            let child_slot = endpoint_slot(endpoint, floorplan)?;
            if channel_routes.is_empty() {
                continue;
            }
            let missing = interface
                .channel_widths
                .enabled_channels()
                .filter(|(channel, _)| !channel_routes.contains_key(channel))
                .map(|(channel, _)| format!("{channel:?}"))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                let missing = missing.join(", ");
                return Err(invalid_floorplan(format!(
                    "{} has a partial AXI route set; missing {missing}",
                    display_endpoint(endpoint),
                )));
            }

            let mut common_bank = None;
            let mut body_levels = Vec::with_capacity(channel_routes.len());
            for (channel, (bank, route)) in channel_routes {
                validate_channel_route(
                    endpoint,
                    channel,
                    bank,
                    &route.route,
                    child_slot,
                    &mut common_bank,
                )?;
                let body_level = super::handshake_level(route, AXI_PIPELINE_DEPTH, || {
                    format!("{} {channel:?}", display_endpoint(endpoint))
                })?;
                body_levels.push((channel, body_level));
            }
            routed.push(Self {
                child_prefix: format!(
                    "{wire_prefix}{}_child",
                    sanitize_identifier_name(&endpoint.top_port)
                ),
                interface,
                body_levels,
            });
        }
        Ok(routed)
    }

    /// The direct catalog maps each top port to exactly one child interface.
    pub(super) fn child_wire(&self) -> (&str, &str) {
        (&self.interface.endpoint.top_port, &self.child_prefix)
    }

    pub(super) fn instantiate(&self, module: &mut Declarations<'_>) -> Result<(), CodegenError> {
        let top = super::m_axi::wire_prefix(&self.interface.endpoint.top_port);
        for &(channel, level) in &self.body_levels {
            self.add_channel(module, &top, channel, level)?;
        }
        Ok(())
    }

    fn add_channel(
        &self,
        module: &mut Declarations<'_>,
        top_prefix: &str,
        channel: AxiChannel,
        body_level: u32,
    ) -> Result<(), CodegenError> {
        let interface = self.interface;
        let child_prefix = self.child_prefix.as_str();
        let info = super::m_axi::channel_info(channel);
        // Declare child wires and pack the two buses in a single protocol order.
        let mut payload_width = 0_u64;
        let mut child = Vec::new();
        let mut top = Vec::new();
        for pin in info.compact_ports() {
            let width = pin.width(
                interface.data_width,
                interface.addr_width,
                interface.id_width,
            );
            let suffix = pin.suffix;
            let wire = format!("{child_prefix}{suffix}");
            if suffix != info.valid && suffix != info.ready {
                child.push(Expr::ident(&wire));
                top.push(Expr::ident(format!("{top_prefix}{suffix}")));
                payload_width += u64::from(width);
            }
            add_wire(module, wire, width)?;
        }
        let name = display_endpoint(&interface.endpoint);
        let width = interface.channel_widths.physical_width(channel);
        let expected_width = width.checked_sub(2).ok_or_else(|| {
            invalid_floorplan(format!(
                "{name} {channel:?} width does not include VALID and READY"
            ))
        })?;
        if payload_width != u64::from(expected_width) || payload_width == 0 {
            return Err(invalid_floorplan(format!(
                "{name} {channel:?} payload width is {payload_width}, expected {expected_width}"
            )));
        }

        let (source_prefix, destination_prefix, din, dout) = if channel.flows_to_memory() {
            (child_prefix, top_prefix, child, top)
        } else {
            (top_prefix, child_prefix, top, child)
        };
        module.add_instance(
            ModuleInstance::new(
                "tapa_hs_pipeline",
                axi_pipeline_instance_name(&interface.endpoint, channel),
            )
            .with_params(vec![
                ParamArg::int("DATA_WIDTH", payload_width),
                ParamArg::int("DEPTH", AXI_PIPELINE_DEPTH),
                ParamArg::int("BODY_LEVEL", body_level),
            ])
            .with_ports(vec![
                PortArg::signal("clk", HANDSHAKE_CLK),
                PortArg::signal("reset", HANDSHAKE_RST),
                PortArg::signal("if_full_n", format!("{source_prefix}{}", info.ready)),
                PortArg::new("if_write_ce", Expr::lit("1'b1")),
                PortArg::signal("if_write", format!("{source_prefix}{}", info.valid)),
                PortArg::new("if_din", Expr::concat(din)),
                PortArg::signal("if_empty_n", format!("{destination_prefix}{}", info.valid)),
                PortArg::new("if_read_ce", Expr::lit("1'b1")),
                PortArg::signal("if_read", format!("{destination_prefix}{}", info.ready)),
                PortArg::new("if_dout", Expr::concat(dout)),
            ]),
        );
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

    const CHILD: (u32, u32) = (1, 0);
    const BANK_SIDE: (u32, u32) = (0, 0);

    fn endpoint() -> AxiEndpoint {
        AxiEndpoint {
            instance: "worker_0".to_owned(),
            port: "mem".to_owned(),
            top_port: "m_axi_mem".to_owned(),
        }
    }

    fn bank(index: u32) -> MemoryBank {
        MemoryBank::Hbm { index }
    }

    fn check(channel: AxiChannel, path: &[Slot]) -> Result<(), CodegenError> {
        validate_channel_route(&endpoint(), channel, bank(0), path, CHILD, &mut None)
    }

    fn message(error: &CodegenError) -> String {
        error.to_string()
    }

    #[test]
    fn forward_channels_start_at_the_child_and_end_at_the_bank() {
        // AR/AW/W carry a request outward, so the child is the source.
        for channel in [
            AxiChannel::ReadAddress,
            AxiChannel::WriteAddress,
            AxiChannel::WriteData,
        ] {
            check(channel, &[CHILD, BANK_SIDE])
                .unwrap_or_else(|e| panic!("{channel:?} should validate: {e}"));
        }
    }

    #[test]
    fn return_channels_start_at_the_bank_and_end_at_the_child() {
        // R/B carry a response back, so the child is the destination.
        for channel in [AxiChannel::ReadData, AxiChannel::WriteResponse] {
            check(channel, &[BANK_SIDE, CHILD])
                .unwrap_or_else(|e| panic!("{channel:?} should validate: {e}"));
        }
    }

    #[test]
    fn a_forward_channel_routed_backwards_is_rejected() {
        // The direction check is the one thing standing between a mirrored
        // floorplan and RTL that wires a request channel the wrong way.
        let error = check(AxiChannel::ReadAddress, &[BANK_SIDE, CHILD])
            .expect_err("a backwards AR route must be rejected");
        assert!(
            message(&error).contains("must start at child slot"),
            "{error}"
        );
    }

    #[test]
    fn a_return_channel_routed_backwards_is_rejected() {
        let error = check(AxiChannel::ReadData, &[CHILD, BANK_SIDE])
            .expect_err("a backwards R route must be rejected");
        assert!(
            message(&error).contains("must end at child slot"),
            "{error}"
        );
    }

    #[test]
    fn a_route_must_cross_at_least_two_slots() {
        let error = check(AxiChannel::ReadAddress, &[CHILD])
            .expect_err("a single-slot route must be rejected");
        assert!(
            message(&error).contains("must cross at least two slots"),
            "{error}"
        );
    }

    #[test]
    fn a_route_that_never_leaves_the_child_slot_is_rejected() {
        // Co-located endpoints are meant to be absent from the plan
        // entirely, so a route whose two ends agree is a contradiction.
        let error = check(AxiChannel::ReadAddress, &[CHILD, CHILD])
            .expect_err("a route within one slot must be rejected");
        assert!(message(&error).contains("both endpoints are in"), "{error}");
    }

    #[test]
    fn channels_of_one_endpoint_must_agree_on_the_bank() {
        let mut common_bank = None;
        validate_channel_route(
            &endpoint(),
            AxiChannel::ReadAddress,
            bank(0),
            &[CHILD, BANK_SIDE],
            CHILD,
            &mut common_bank,
        )
        .expect("first channel establishes the bank");

        let error = validate_channel_route(
            &endpoint(),
            AxiChannel::ReadData,
            bank(1),
            &[BANK_SIDE, CHILD],
            CHILD,
            &mut common_bank,
        )
        .expect_err("a second bank on one endpoint must be rejected");
        assert!(
            message(&error).contains("routes channels to both"),
            "{error}"
        );
    }

    #[test]
    fn channels_of_one_endpoint_must_agree_on_the_bank_side_slot() {
        let mut common_bank = None;
        validate_channel_route(
            &endpoint(),
            AxiChannel::ReadAddress,
            bank(0),
            &[CHILD, BANK_SIDE],
            CHILD,
            &mut common_bank,
        )
        .expect("first channel establishes the bank-side slot");

        // Same bank, but reached from a different slot.
        let error = validate_channel_route(
            &endpoint(),
            AxiChannel::ReadData,
            bank(0),
            &[(2, 2), CHILD],
            CHILD,
            &mut common_bank,
        )
        .expect_err("two bank-side slots on one endpoint must be rejected");
        assert!(
            message(&error).contains("different bank-side slots"),
            "{error}"
        );
    }

    #[test]
    fn agreeing_channels_accumulate_without_error() {
        let mut common_bank = None;
        for (channel, slots) in [
            (AxiChannel::ReadAddress, [CHILD, BANK_SIDE]),
            (AxiChannel::WriteAddress, [CHILD, BANK_SIDE]),
            (AxiChannel::WriteData, [CHILD, BANK_SIDE]),
            (AxiChannel::ReadData, [BANK_SIDE, CHILD]),
            (AxiChannel::WriteResponse, [BANK_SIDE, CHILD]),
        ] {
            validate_channel_route(
                &endpoint(),
                channel,
                bank(0),
                &slots,
                CHILD,
                &mut common_bank,
            )
            .unwrap_or_else(|e| panic!("{channel:?} should validate: {e}"));
        }
        assert_eq!(common_bank, Some((bank(0), BANK_SIDE)));
    }
}
