//! Validation and RTL wiring for floorplanned distributed control.

use std::collections::{BTreeMap, BTreeSet};

use tapa_ir::floorplan::FloorplanResult;
use tapa_ir::transforms::{FlatProjection, OccurrenceId};
use tapa_ir::{
    control_pipeline_instance_name, global_controller_instance_name,
    local_controller_instance_name, scope_controller_instance_name, ControlChannel, PipelineScheme,
    RoutedChannel, TaskInstance,
};
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{AlwaysBlock, Expr, ModuleInstance, ParamArg, PortArg, Statement};
use tapa_rtl::module::sanitize_identifier_name;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::Width;
use tapa_rtl::signal::SignalKind::{Reg, Wire};
use tapa_rtl::signal::{Signal, SignalKind};

use super::{invalid_floorplan, passthrough, route_endpoints, ControlSource, Slot};
use crate::error::CodegenError;
use crate::instance_signals::{InstanceSignals, CONTROLLER_HANDSHAKE};
use crate::rtl_state::{MMapConnection, TopologyWithRtl};

const CHILDREN_DONE: &str = "__tapa_control_children_done";
const CHILDREN_CLEAR: &str = "__tapa_control_children_clear";
pub const FABRIC_RESET_N: &str = "__tapa_control_fabric_reset_n";

/// `max_fanout` applied to the active-high reset net (`ap_rst`) in
/// floorplanned builds so Vivado replicates the driver and keeps reset
/// distribution local to each SLR. The fabric reset otherwise fans out to
/// every FIFO/AXI endpoint across all SLRs.
const FABRIC_RESET_MAX_FANOUT: u32 = 256;

/// The active-high reset signal declaration, with a `max_fanout` attribute
/// when distributed control is active (the floorplanned fabric reset) and a
/// plain wire for non-floorplanned builds.
#[must_use]
pub fn fabric_reset_signal(distributed_control: bool) -> Signal {
    use tapa_protocol::HANDSHAKE_RST;
    let mut signal = Signal::new(HANDSHAKE_RST, Wire, None);
    if distributed_control {
        signal.attribute = Some(format!("max_fanout = {FABRIC_RESET_MAX_FANOUT}"));
    }
    signal
}

/// Physical leaves that have not yet been matched to a control owner.
type PhysicalChildren<'a> = BTreeMap<String, (&'a str, &'a TaskInstance)>;

#[derive(PartialEq, Eq)]
struct FeedForwardRoute<'a> {
    path: &'a [Slot],
    scheme: PipelineScheme,
    reg_regions: &'a [Slot],
    body_level: u32,
    latency: u32,
}

/// The floorplan's control routes keyed by (child instance, channel); each
/// child consumes its entries as planning validates them.
type PlannedRoutes<'a> = BTreeMap<(&'a str, ControlChannel), FeedForwardRoute<'a>>;

#[derive(Debug)]
struct PayloadField {
    output: String,
    source: Expr,
    width: u32,
    lsb: u32,
}

#[derive(Debug)]
struct ChildControlPlan {
    owner: Option<OccurrenceId>,
    signals: InstanceSignals,
    launch_width: u32,
    payload: Vec<PayloadField>,
    // Launch and Reset must follow the same route. Some(0) still has
    // Head and Tail stages, whereas None is a direct connection.
    launch_reset_body_level: Option<u32>,
    completion_body_level: Option<u32>,
}

#[derive(Debug)]
struct ScopeControlPlan {
    child: ChildControlPlan,
    completion_signals: Vec<String>,
}

/// A fully validated distributed-control projection for one flattened top.
///
/// Construction is read-only and happens before codegen clears the attached
/// HLS body. Once this value exists, every controller placement and every
/// required typed route is known to be complete and directionally consistent.
#[derive(Debug)]
pub struct DistributedControlPlan {
    children: BTreeMap<String, ChildControlPlan>,
    scopes: BTreeMap<OccurrenceId, ScopeControlPlan>,
    root_completion_signals: Option<Vec<String>>,
    /// The `drained` nets of the top's output rings: the root is done only
    /// once each holds, but a drained ring is also the idle state, so they
    /// never gate its clear.
    drained_signals: Vec<String>,
    flush_cycles: u32,
}

impl DistributedControlPlan {
    pub(super) fn from_floorplan(
        state: &TopologyWithRtl,
        physical: PhysicalChildren<'_>,
        mmap_connections: &BTreeMap<String, MMapConnection>,
        wire_prefix: &str,
    ) -> Result<Option<Self>, CodegenError> {
        let Some(floorplan) = state.floorplan.as_ref() else {
            return if state.flat_projection.is_some() {
                Self::from_topology(state, physical, mmap_connections, wire_prefix).map(Some)
            } else {
                Ok(None)
            };
        };
        let Some(global_region) = floorplan.regions.get(global_controller_instance_name()) else {
            if state.flat_projection.is_some() && state.supports_distributed_control() {
                return Err(invalid_floorplan(
                    "scoped flat control is missing global controller placement",
                ));
            }
            if floorplan
                .routes
                .iter()
                .any(|route| matches!(route.channel, RoutedChannel::Control { .. }))
            {
                return Err(invalid_floorplan(
                    "control routes are present without a global controller placement",
                ));
            }
            return Ok(None);
        };
        if !state.supports_distributed_control() {
            return Err(invalid_floorplan(format!(
                "global controller placement cannot be realized for task `{}`",
                state.design.top,
            )));
        }

        validate_control_axi_placement(state, floorplan, global_region)?;
        let global_slot = global_region.atomic_slot().ok_or_else(|| {
            invalid_floorplan(format!(
                "global controller has non-atomic placement `{global_region}`",
            ))
        })?;

        let mut plan = Self::from_topology(state, physical, mmap_connections, wire_prefix)?;
        let (mut planned_routes, max_data_latency) =
            collect_control_routes(floorplan, &plan.children)?;
        let (flush_cycles, max_reset_latency) = route_children(
            &mut plan.children,
            floorplan,
            &mut planned_routes,
            global_slot,
        )?;
        if let Some(((instance, channel), _)) = planned_routes.into_iter().next() {
            return Err(invalid_floorplan(format!(
                "child `{instance}` has unexpected {channel:?} route",
            )));
        }
        plan.flush_cycles = flush_cycles.max(
            max_reset_latency
                .checked_add(max_data_latency)
                .ok_or_else(|| invalid_floorplan("data-fabric reset latency exceeds u32"))?,
        );
        Ok(Some(plan))
    }

    /// Build each child's payload from its original invocation exactly once.
    /// Physical routes supply only the pipeline depths.
    fn from_topology(
        state: &TopologyWithRtl,
        mut physical: PhysicalChildren<'_>,
        mmap_connections: &BTreeMap<String, MMapConnection>,
        wire_prefix: &str,
    ) -> Result<Self, CodegenError> {
        let mut plan = Self {
            children: BTreeMap::new(),
            scopes: BTreeMap::new(),
            root_completion_signals: None,
            drained_signals: drained_signals(state),
            flush_cycles: 0,
        };
        if let Some(projection) = &state.flat_projection {
            plan.retain_scopes(
                state,
                projection,
                &mut physical,
                mmap_connections,
                wire_prefix,
            )?;
        }
        for (instance, (definition, invocation)) in physical {
            let child = build_child_plan(
                state,
                definition,
                &instance,
                invocation,
                ControlSource::Parent(mmap_connections),
                wire_prefix,
            )?;
            plan.children.insert(instance, child);
        }
        Ok(plan)
    }

    /// Keep original invocation boundaries while the datapath uses flat leaves.
    fn retain_scopes(
        &mut self,
        state: &TopologyWithRtl,
        projection: &FlatProjection,
        physical: &mut PhysicalChildren<'_>,
        mmap_connections: &BTreeMap<String, MMapConnection>,
        wire_prefix: &str,
    ) -> Result<(), CodegenError> {
        validate_scope_inventory(state, projection)?;
        let mut root = Vec::new();
        for (index, occurrence) in projection.occurrences.iter().enumerate().skip(1) {
            let id = OccurrenceId(index);
            let invocation = projection
                .source_invocation(&state.design, id)
                .ok_or_else(|| {
                    invalid_floorplan("flat projection has an unresolved original invocation")
                })?;
            let parent = occurrence.parent.expect("non-root occurrence has an owner");
            let owner = (parent != OccurrenceId(0)).then_some(parent);
            let instance = &occurrence.global_name;
            let is_scope = occurrence.flat_endpoint.is_none();
            if is_scope {
                if physical.contains_key(instance) {
                    return Err(invalid_floorplan(format!(
                        "upper scope `{instance}` collides with a physical child"
                    )));
                }
            } else {
                let (definition, flat_invocation) = physical.remove(instance).ok_or_else(|| {
                    invalid_floorplan(format!("projected leaf `{instance}` has no control plan"))
                })?;
                validate_scalar_arguments(
                    state.design.tasks.get(definition),
                    definition,
                    instance,
                    flat_invocation,
                )?;
            }
            // Projection order is parent first. The owner supplies both the
            // forwarding registers and the controller that waits for this child.
            let (source, completions) = match owner {
                None => (ControlSource::Parent(mmap_connections), &mut root),
                Some(id) => {
                    let scope = self.scopes.get_mut(&id).ok_or_else(|| {
                        invalid_floorplan(format!(
                            "generated child `{instance}` has no control owner"
                        ))
                    })?;
                    (
                        ControlSource::Scope {
                            instance: scope.child.signals.wire_base(),
                            task: projection
                                .source_task(&state.design, id)
                                .expect("resolved invocation has an owner task"),
                        },
                        &mut scope.completion_signals,
                    )
                }
            };
            let mut child = build_child_plan(
                state,
                &occurrence.source.as_ref().expect("child definition").0,
                instance,
                invocation,
                source,
                wire_prefix,
            )?;
            if !child.signals.is_autorun {
                completions.push(child.signals.is_done_name());
            }
            child.owner = owner;
            if is_scope {
                self.scopes.insert(
                    id,
                    ScopeControlPlan {
                        child,
                        completion_signals: Vec::new(),
                    },
                );
            } else {
                self.children.insert(instance.clone(), child);
            }
        }
        self.root_completion_signals = Some(root);
        Ok(())
    }

    pub(super) fn instantiate_child(
        &self,
        module: Option<&mut MutableModule>,
        instance: &str,
    ) -> Result<&InstanceSignals, CodegenError> {
        let child = self.children.get(instance).ok_or_else(|| {
            invalid_floorplan(format!("generated child `{instance}` has no control plan"))
        })?;
        if let Some(module) = module {
            self.instantiate(module, child, Wire)?;
        }
        Ok(&child.signals)
    }

    pub(super) fn child_reset_name(instance: &str) -> String {
        format!("{}__reset_n", control_wire_prefix(instance))
    }

    fn instantiate(
        &self,
        module: &mut MutableModule,
        child: &ChildControlPlan,
        payload_kind: SignalKind,
    ) -> Result<(), CodegenError> {
        use ControlChannel::{Completion, Launch, Reset};

        let owner = child
            .owner
            .map(|id| self.scopes[&id].child.signals.instance_name());
        let signals = &child.signals;
        let instance = signals.instance_name();
        // A scope exposes its full controller handshake even when detached.
        let pins = if payload_kind == Reg {
            &CONTROLLER_HANDSHAKE
        } else {
            signals.handshake()
        };
        for pin in pins {
            module.add_signal(Signal::new(signals.name(pin), Wire, None))?;
        }
        if !signals.is_autorun {
            module.add_signal(Signal::new(signals.is_done_name(), Wire, None))?;
        }

        let prefix = control_wire_prefix(instance);
        let launch_input = format!("{prefix}__launch_input");
        let launch_output = format!("{prefix}__launch_output");
        let reset_n = Self::child_reset_name(instance);
        let local_completion = format!("{prefix}__local_completion");

        for name in [&launch_input, &launch_output] {
            module.add_signal(Signal::new(name, Wire, Width::bits(child.launch_width)))?;
        }
        module.add_signal(Signal::new(&reset_n, Wire, None))?;
        module.add_signal(Signal::new(&local_completion, Wire, None))?;

        // Each field enters the bundle at its own width, through a wire of
        // that width: a parent wire wider or narrower than the child's port
        // would otherwise shift every field above it.
        let mut launch_fields = Vec::new();
        for (index, field) in child.payload.iter().enumerate().rev() {
            let sized = format!("{prefix}__field{index}");
            module.add_signal(Signal::new(&sized, Wire, Width::bits(field.width)))?;
            module.drive(&sized, field.source.clone());
            launch_fields.push(Expr::ident(sized));
        }
        if !signals.is_autorun {
            launch_fields.push(Expr::ident(scope_signal(owner, "release")));
        }
        launch_fields.push(Expr::ident(scope_signal(owner, "start")));
        module.drive(&launch_input, concat_or_scalar(launch_fields));

        child.connect(module, Launch, &launch_input, &launch_output);
        child.connect(module, Reset, HANDSHAKE_RST_N, &reset_n);

        for field in &child.payload {
            module.add_signal(Signal::new(
                &field.output,
                payload_kind,
                Width::bits(field.width),
            ))?;
            if payload_kind == Reg {
                module.add_always(AlwaysBlock::posedge(
                    HANDSHAKE_CLK,
                    vec![Statement::NonblockingAssign {
                        lhs: Expr::ident(&field.output),
                        rhs: field.source.clone(),
                    }],
                ));
            } else {
                module.drive(
                    &field.output,
                    select_bits(&launch_output, field.lsb, field.width),
                );
            }
        }

        module.add_instance(child.controller(&launch_output, &reset_n, &local_completion));
        if !signals.is_autorun {
            child.connect(
                module,
                Completion,
                &local_completion,
                &signals.is_done_name(),
            );
        }
        Ok(())
    }

    pub(super) fn instantiate_global(
        &self,
        module: &mut MutableModule,
        completion_signals: &[String],
    ) -> Result<(), CodegenError> {
        for scope in self.scopes.values() {
            self.instantiate(module, &scope.child, Reg)?;
            self.instantiate_controller(
                module,
                Some(&scope.child.signals),
                &scope.completion_signals,
            )?;
        }
        let root = self
            .root_completion_signals
            .as_deref()
            .unwrap_or(completion_signals);
        self.instantiate_controller(module, None, root)
    }

    /// The root and retained scopes use the same controller. Only the
    /// root owns the fabric reset and waits for output rings to drain.
    fn instantiate_controller(
        &self,
        module: &mut MutableModule,
        scope: Option<&InstanceSignals>,
        completions: &[String],
    ) -> Result<(), CodegenError> {
        let owner = scope.map(InstanceSignals::instance_name);
        let start = scope_signal(owner, "start");
        let release = scope_signal(owner, "release");
        module.add_signal(Signal::new(&start, Wire, None))?;
        module.add_signal(Signal::new(&release, Wire, None))?;
        let name = owner.map_or_else(
            || global_controller_instance_name().to_owned(),
            scope_controller_instance_name,
        );
        let mut controller = ModuleInstance::new("tapa_global_controller", name);
        let (done, clear, reset) = if scope.is_some() {
            let (done, clear) = done_and_clear(completions, &[]);
            (done, clear, Expr::lit(""))
        } else {
            for name in [CHILDREN_DONE, CHILDREN_CLEAR, FABRIC_RESET_N] {
                module.add_signal(Signal::new(name, Wire, None))?;
            }
            let (done, clear) = done_and_clear(completions, &self.drained_signals);
            module.drive(CHILDREN_DONE, done);
            module.drive(CHILDREN_CLEAR, clear);
            controller
                .params
                .push(ParamArg::int("FLUSH_CYCLES", self.flush_cycles));
            (
                Expr::ident(CHILDREN_DONE),
                Expr::ident(CHILDREN_CLEAR),
                Expr::ident(FABRIC_RESET_N),
            )
        };
        let handshake = |pin| {
            let signal = scope.map_or_else(|| Expr::ident(pin), |signals| signals.expr(pin));
            PortArg::new(pin, signal)
        };
        module.add_instance(controller.with_ports(vec![
            passthrough(HANDSHAKE_CLK),
            passthrough(HANDSHAKE_RST_N),
            handshake(HANDSHAKE_START),
            PortArg::new("children_done", done),
            PortArg::new("children_clear", clear),
            PortArg::signal("launch_start", start),
            PortArg::signal("launch_release", release),
            PortArg::new("fabric_reset_n", reset),
            handshake(HANDSHAKE_DONE),
            handshake(HANDSHAKE_READY),
            handshake(HANDSHAKE_IDLE),
        ]));
        Ok(())
    }
}

/// A controller's `children_done` and `children_clear` conditions: every
/// completion signal high and every `drained` net held, and every
/// completion signal low.
fn done_and_clear(completion_signals: &[String], drained: &[String]) -> (Expr, Expr) {
    let done = Expr::all(completion_signals.iter().chain(drained).map(Expr::ident));
    let clear = Expr::all(
        completion_signals
            .iter()
            .map(|signal| Expr::logical_not(Expr::ident(signal))),
    );
    (done, clear)
}

/// The `drained` nets of the top's output rings (see `rings`).
fn drained_signals(state: &TopologyWithRtl) -> Vec<String> {
    state
        .data_design()
        .rings()
        .iter()
        .filter(|ring| !ring.input)
        .map(|ring| super::rings::drained_name(&ring.port))
        .collect()
}

/// Validate the top control AXI-Lite placement against the global controller
/// region: the block must be placed exactly when the top instantiates it, and
/// in the global controller region.
fn validate_control_axi_placement(
    state: &TopologyWithRtl,
    floorplan: &FloorplanResult,
    global_region: &tapa_ir::Coor,
) -> Result<(), CodegenError> {
    match (
        state.top_instantiates_control_s_axi(),
        floorplan.regions.get("control_s_axi_U"),
    ) {
        (true, None) => Err(invalid_floorplan(
            "top control AXI-Lite is missing placement 'control_s_axi_U'",
        )),
        (true, Some(control_region)) if control_region != global_region => Err(
            invalid_floorplan(format!(
                "control_s_axi_U is placed in `{control_region}`, expected global controller region `{global_region}`",
            )),
        ),
        (false, Some(_)) => Err(invalid_floorplan(
            "unexpected control_s_axi_U placement without a generated top control AXI-Lite block",
        )),
        (true, Some(_)) | (false, None) => Ok(()),
    }
}

/// Collect the floorplan's control routes keyed by (child instance, channel),
/// rejecting routes that name unknown instances or duplicate a channel. The
/// second return value is the maximum latency over the non-control (data)
/// routes, which bounds the fabric reset flush.
fn collect_control_routes<'a>(
    floorplan: &'a FloorplanResult,
    children: &BTreeMap<String, ChildControlPlan>,
) -> Result<(PlannedRoutes<'a>, u32), CodegenError> {
    let mut planned_routes = PlannedRoutes::new();
    let mut max_data_latency = 0_u32;
    for route in &floorplan.routes {
        let body_level = route
            .body_level()
            .ok_or_else(|| invalid_floorplan("pipeline Body level exceeds u32"))?;
        let latency = body_level
            .checked_add(2)
            .ok_or_else(|| invalid_floorplan("pipeline latency exceeds u32"))?;
        let RoutedChannel::Control { instance, channel } = &route.channel else {
            max_data_latency = max_data_latency.max(latency);
            continue;
        };
        if !children.contains_key(instance) {
            return Err(invalid_floorplan(format!(
                "control route names unknown child instance `{instance}`",
            )));
        }
        let planned = FeedForwardRoute {
            path: &route.route,
            scheme: route.scheme,
            reg_regions: &route.reg_regions,
            body_level,
            latency,
        };
        if planned_routes
            .insert((instance, *channel), planned)
            .is_some()
        {
            return Err(invalid_floorplan(format!(
                "child `{instance}` has more than one {channel:?} route",
            )));
        }
    }
    Ok((planned_routes, max_data_latency))
}

/// Apply the physical leaf routes. Return the longest reset + completion
/// path and the longest reset path for the data-fabric flush bound.
fn route_children<'a>(
    children: &'a mut BTreeMap<String, ChildControlPlan>,
    floorplan: &FloorplanResult,
    planned_routes: &mut PlannedRoutes<'a>,
    global_slot: Slot,
) -> Result<(u32, u32), CodegenError> {
    let mut flush_cycles = 0;
    let mut max_reset_latency = 0;
    for (instance, child) in children {
        let child_slot = child_placement_slot(floorplan, instance)?;
        let mut take = |channel| {
            let route = planned_routes.remove(&(instance.as_str(), channel));
            let expected = match channel {
                ControlChannel::Launch | ControlChannel::Reset => (global_slot, child_slot),
                ControlChannel::Completion if child.signals.is_autorun => {
                    if route.is_some() {
                        return Err(invalid_floorplan(format!(
                            "autorun child `{instance}` must not have a Completion route",
                        )));
                    }
                    return Ok(None);
                }
                ControlChannel::Completion => (child_slot, global_slot),
            };
            checked_control_route(instance, channel, route, expected)
        };
        let launch = take(ControlChannel::Launch)?;
        let reset = take(ControlChannel::Reset)?;
        let completion = take(ControlChannel::Completion)?;
        if launch != reset {
            return Err(invalid_floorplan(format!(
                "child `{instance}` Launch and Reset routes must be identical",
            )));
        }

        let reset_latency = reset.as_ref().map_or(0, |route| route.latency);
        let completion_latency = completion.as_ref().map_or(0, |route| route.latency);
        max_reset_latency = max_reset_latency.max(reset_latency);
        flush_cycles = flush_cycles.max(reset_latency.checked_add(completion_latency).ok_or_else(
            || {
                invalid_floorplan(format!(
                    "child `{instance}` reset flush latency exceeds u32",
                ))
            },
        )?);
        child.launch_reset_body_level = launch.map(|route| route.body_level);
        child.completion_body_level = completion.map(|route| route.body_level);
    }
    Ok((flush_cycles, max_reset_latency))
}

/// The child's placement slot, checked to be atomic and co-located with its
/// local controller.
fn child_placement_slot(floorplan: &FloorplanResult, instance: &str) -> Result<Slot, CodegenError> {
    let child_region = floorplan.regions.get(instance).ok_or_else(|| {
        invalid_floorplan(format!("child `{instance}` has no instance placement"))
    })?;
    let child_slot = child_region.atomic_slot().ok_or_else(|| {
        invalid_floorplan(format!(
            "child `{instance}` has non-atomic placement `{child_region}`",
        ))
    })?;
    let local_name = local_controller_instance_name(instance);
    let local_region = floorplan.regions.get(&local_name).ok_or_else(|| {
        invalid_floorplan(format!(
            "child `{instance}` has no local controller placement `{local_name}`",
        ))
    })?;
    if local_region != child_region {
        return Err(invalid_floorplan(format!(
            "local controller `{local_name}` is placed in `{local_region}`, expected `{child_region}`",
        )));
    }
    Ok(child_slot)
}

fn validate_scope_inventory(
    state: &TopologyWithRtl,
    projection: &FlatProjection,
) -> Result<(), CodegenError> {
    let mut names = BTreeSet::from([global_controller_instance_name().to_owned()]);
    for occurrence in projection.occurrences.iter().skip(1) {
        let mut generated = vec![local_controller_instance_name(&occurrence.global_name)];
        if occurrence.flat_endpoint.is_some() {
            generated.push(sanitize_identifier_name(&occurrence.global_name));
        } else {
            generated.push(scope_controller_instance_name(&occurrence.global_name));
            if let Some(floorplan) = &state.floorplan {
                let global_region = floorplan.regions.get(global_controller_instance_name());
                for name in &generated {
                    if floorplan.regions.get(name) != global_region {
                        return Err(invalid_floorplan(format!(
                            "upper scope controller `{name}` must be placed with the global controller")));
                    }
                }
            }
        }
        for name in generated {
            if !names.insert(name.clone()) {
                return Err(invalid_floorplan(format!(
                    "generated control instance `{name}` is not unique"
                )));
            }
        }
    }
    Ok(())
}

fn checked_control_route<'a>(
    instance: &str,
    channel: ControlChannel,
    route: Option<FeedForwardRoute<'a>>,
    expected: (Slot, Slot),
) -> Result<Option<FeedForwardRoute<'a>>, CodegenError> {
    match (expected.0 != expected.1, route) {
        (false, None) => Ok(None),
        (false, Some(_)) => Err(invalid_floorplan(format!(
            "child `{instance}` has a {channel:?} route despite co-located endpoints",
        ))),
        (true, None) => Err(invalid_floorplan(format!(
            "cross-slot child `{instance}` is missing its {channel:?} route",
        ))),
        (true, Some(route)) => {
            let describe = || format!("child `{instance}` {channel:?}");
            if route_endpoints(route.path, describe)? != expected {
                return Err(invalid_floorplan(format!(
                    "{} route has inconsistent direction",
                    describe()
                )));
            }
            super::validate_body_regions(route.path, route.reg_regions, describe)?;
            Ok(Some(route))
        }
    }
}

fn validate_scalar_arguments(
    child: Option<&tapa_ir::Task>,
    child_name: &str,
    instance: &str,
    invocation: &TaskInstance,
) -> Result<(), CodegenError> {
    if let Some(child) = child {
        for port in child.ports.iter().filter(|port| port.cat.is_scalar()) {
            if invocation
                .args
                .get(&port.name)
                .is_none_or(|argument| !argument.cat.is_scalar())
            {
                return Err(invalid_floorplan(format!(
                    "child `{instance}` scalar port `{}.{}` requires a scalar argument",
                    child_name, port.name
                )));
            }
        }
    }
    Ok(())
}

fn build_child_plan(
    state: &TopologyWithRtl,
    child_name: &str,
    instance: &str,
    invocation: &TaskInstance,
    source: ControlSource<'_>,
    wire_prefix: &str,
) -> Result<ChildControlPlan, CodegenError> {
    let child = state.design.tasks.get(child_name);
    validate_scalar_arguments(child, child_name, instance, invocation)?;
    let signals = InstanceSignals::for_invocation(instance, invocation, wire_prefix);
    let mut next_lsb = if signals.is_autorun { 1 } else { 2 };
    let mut fields = Vec::new();
    let rtl_instance = signals.wire_base();
    for (port_name, arg) in &invocation.args {
        for (output, source) in source.signals(child, rtl_instance, port_name, arg)? {
            let width = if arg.cat.is_scalar() {
                resolve_scalar_width(state, child_name, child, port_name)?
            } else {
                tapa_protocol::AXI_ADDR_WIDTH
            };
            if width == 0 {
                return Err(invalid_floorplan(format!(
                    "child `{instance}` argument `{port_name}` has zero width",
                )));
            }
            fields.push(PayloadField {
                output,
                source,
                width,
                lsb: next_lsb,
            });
            next_lsb = next_lsb.checked_add(width).ok_or_else(|| {
                invalid_floorplan(format!(
                    "the Launch width of child `{instance}` exceeds u32::MAX"
                ))
            })?;
        }
    }
    Ok(ChildControlPlan {
        owner: None,
        signals,
        launch_width: next_lsb,
        payload: fields,
        launch_reset_body_level: None,
        completion_body_level: None,
    })
}

fn resolve_scalar_width(
    state: &TopologyWithRtl,
    child_name: &str,
    child: Option<&tapa_ir::Task>,
    port_name: &str,
) -> Result<u32, CodegenError> {
    let rtl_width = state.module_map.get(child_name).and_then(|module| {
        let module = &module.inner;
        module
            .find_port(port_name)?
            .bit_width_with_parameters(&module.parameters)
    });
    let topology_width = child
        .and_then(|task| task.port(port_name))
        .map(|port| port.width);
    let topology_width = topology_width.filter(|width| *width > 0).ok_or_else(|| {
        invalid_floorplan(format!(
            "cannot resolve topology scalar width for `{child_name}.{port_name}`",
        ))
    })?;
    if let Some(rtl_width) = rtl_width {
        if rtl_width != topology_width {
            return Err(invalid_floorplan(format!(
                "scalar width mismatch for `{child_name}.{port_name}`: topology is {topology_width} bits but RTL is {rtl_width} bits",
            )));
        }
    }
    Ok(topology_width)
}

impl ChildControlPlan {
    /// Detached children hold start until ready. Only joined children
    /// consume release and report done and idle.
    fn controller(&self, launch: &str, reset_n: &str, completion: &str) -> ModuleInstance {
        let signals = &self.signals;
        let start = if self.launch_width == 1 {
            Expr::ident(launch)
        } else {
            Expr::index(Expr::ident(launch), Expr::int(0))
        };
        let joined = |value| {
            if signals.is_autorun {
                Expr::lit("1'b0")
            } else {
                value
            }
        };
        let name = local_controller_instance_name(signals.instance_name());
        ModuleInstance::new("tapa_local_controller", name)
            .with_params(vec![ParamArg::int("AUTORUN", signals.is_autorun)])
            .with_ports(vec![
                passthrough(HANDSHAKE_CLK),
                PortArg::signal("reset_n", reset_n),
                PortArg::new("launch_start", start),
                PortArg::new(
                    "launch_release",
                    joined(Expr::index(Expr::ident(launch), Expr::int(1))),
                ),
                PortArg::new("child_done", joined(signals.expr(HANDSHAKE_DONE))),
                PortArg::new("child_ready", signals.expr(HANDSHAKE_READY)),
                PortArg::new("child_idle", joined(signals.expr(HANDSHAKE_IDLE))),
                PortArg::new("child_start", signals.expr(HANDSHAKE_START)),
                PortArg::signal("completion", completion),
            ])
    }

    /// Launch and reset take the same path. Completion travels back alone.
    fn connect(
        &self,
        module: &mut MutableModule,
        channel: ControlChannel,
        input: &str,
        output: &str,
    ) {
        let (level, width) = match channel {
            ControlChannel::Launch => (self.launch_reset_body_level, self.launch_width),
            ControlChannel::Reset => (self.launch_reset_body_level, 1),
            ControlChannel::Completion => (self.completion_body_level, 1),
        };
        let Some(level) = level else {
            module.drive(output, Expr::ident(input));
            return;
        };
        let name = control_pipeline_instance_name(self.signals.instance_name(), channel);
        module.add_instance(
            ModuleInstance::new("tapa_control_pipeline", name)
                .with_params(vec![
                    ParamArg::int("WIDTH", width),
                    ParamArg::int("BODY_LEVEL", level),
                ])
                .with_ports(vec![
                    PortArg::signal("clk", HANDSHAKE_CLK),
                    PortArg::signal("in_data", input),
                    PortArg::signal("out_data", output),
                ]),
        );
    }
}

fn select_bits(signal: &str, lsb: u32, width: u32) -> Expr {
    if width == 1 {
        Expr::index(Expr::ident(signal), Expr::int(u64::from(lsb)))
    } else {
        Expr::range(
            Expr::ident(signal),
            Expr::int(u64::from(lsb + width - 1)),
            Expr::int(u64::from(lsb)),
        )
    }
}

fn concat_or_scalar(mut fields: Vec<Expr>) -> Expr {
    if fields.len() == 1 {
        fields.pop().expect("one field")
    } else {
        Expr::concat(fields)
    }
}

fn control_wire_prefix(instance: &str) -> String {
    format!("__tapa_control_{}", sanitize_identifier_name(instance))
}

fn scope_signal(scope: Option<&str>, signal: &str) -> String {
    scope.map_or_else(
        || format!("__tapa_control_{signal}"),
        |instance| format!("{}__{signal}", control_wire_prefix(instance)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_bit_selection_uses_an_index() {
        assert_eq!(select_bits("bundle", 3, 1).to_string(), "bundle[3]");
    }

    #[test]
    fn multi_bit_selection_uses_the_exact_range() {
        assert_eq!(select_bits("bundle", 2, 64).to_string(), "bundle[65:2]");
    }
}
