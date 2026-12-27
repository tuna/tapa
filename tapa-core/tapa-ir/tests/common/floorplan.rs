//! Shared placements for generated RTL and published packages.

pub fn empty_floorplan(device: &str, grid: (u32, u32)) -> tapa_ir::FloorplanResult {
    use std::collections::BTreeMap;
    tapa_ir::FloorplanResult {
        device: device.into(),
        grid,
        regions: BTreeMap::new(),
        routes: Vec::new(),
        slot_usage: BTreeMap::new(),
    }
}

/// Global controller in the first slot, leaves and their controllers in
/// the second. Joined leaves return Completion, including those whose
/// enclosing scope is detached.
pub fn control_floorplan(
    [global, leaf]: [tapa_ir::floorplan::Slot; 2],
    scheme: tapa_ir::PipelineScheme,
    children: &[(&str, bool)],
) -> tapa_ir::FloorplanResult {
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name,
        ControlChannel::{Completion, Launch, Reset},
        Coor, PipelineRoute, PipelineScheme, RoutedChannel,
    };
    let central = Coor::slot(global.0, global.1);
    let remote = Coor::slot(leaf.0, leaf.1);
    let mut plan = empty_floorplan("u280", (2, 1));
    plan.regions
        .insert(global_controller_instance_name().into(), central);
    for &(instance, joined) in children {
        plan.regions.insert(instance.into(), remote);
        plan.regions
            .insert(local_controller_instance_name(instance), remote);
        for channel in [Launch, Reset]
            .into_iter()
            .chain(joined.then_some(Completion))
        {
            plan.routes.push(PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: instance.into(),
                    channel,
                },
                route: if channel == Completion {
                    vec![leaf, global]
                } else {
                    vec![global, leaf]
                },
                scheme,
                reg_regions: if scheme == PipelineScheme::Double {
                    vec![global]
                } else {
                    Vec::new()
                },
            });
        }
    }
    plan
}
