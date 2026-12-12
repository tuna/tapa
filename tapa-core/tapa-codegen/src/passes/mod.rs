//! The typed pass pipeline. The driver prepares and validates each task's
//! inputs before mutation, then lends each pass the fields it needs.

pub mod async_mmap;
mod axi_pipeline;
mod children;
mod cleanup;
mod distributed_control;
mod fifos;
mod frames;
pub mod m_axi;
mod rings;
mod s_axi;

use std::collections::{BTreeMap, BTreeSet};

use tapa_ir::floorplan::Slot;
use tapa_ir::{Arg, ArgSource, Design, MemoryGeometry, Task};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::module::{sanitize_array_name, sanitize_identifier_name};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::VerilogModule;

use self::axi_pipeline::DirectAxiPipelinePlan;
use self::distributed_control::DistributedControlPlan;
use crate::error::CodegenError;
use crate::rtl_state::{MMapConnection, TopologyWithRtl};
use crate::state::ModuleTable;

/// Only staging and this split borrow the complete topology.
pub struct DesignPassCtx<'a> {
    pub design: &'a Design,
    floorplanned: bool,
    pub modules: &'a mut ModuleTable,
    pub fsms: &'a mut ModuleTable,
    pub artifacts: crate::ArtifactManifest,
}

impl<'a> DesignPassCtx<'a> {
    pub(crate) fn new(state: &'a mut TopologyWithRtl) -> Self {
        Self {
            design: state
                .flat_projection
                .as_ref()
                .map_or(&state.design, |projection| &projection.flat),
            floorplanned: state.floorplan.is_some(),
            modules: &mut state.module_map,
            fsms: &mut state.fsm_modules,
            artifacts: crate::ArtifactManifest::new(),
        }
    }
}

/// Precomputed per-task inputs the pass group consumes.
///
/// Everything here is a pure function of the design/floorplan state as it
/// stands when the task's group starts, so computing it up front preserves
/// the validate-before-mutation ordering.
pub struct TaskStageInputs {
    /// Top-level frame arguments in interface order, shared by control and movers.
    rings: Vec<tapa_ir::Ring>,
    /// Escape for private child wires when a parent already occupies their names.
    wire_prefix: String,
    /// Aggregated + validated mmap connections for the task.
    mmap_conns: BTreeMap<String, MMapConnection>,
    /// Physical stream crossings belong to the flattened top's FIFO namespace.
    stream_levels: BTreeMap<String, u32>,
    /// Floorplan-routed direct M-AXI pipeline plan (top task only).
    axi_pipeline_plan: Option<DirectAxiPipelinePlan>,
    /// Distributed control plan (top task only).
    control_plan: Option<DistributedControlPlan>,
    /// Value of `TopologyWithRtl::top_instantiates_control_s_axi`, staged
    /// here because the predicate reads across design + module table. The
    /// value is stable: no pass adds or removes `s_axi_control_*` ports.
    top_instantiates_control_s_axi: bool,
}

impl TaskStageInputs {
    /// Compute every per-task plan up front so ambiguous child identities and
    /// malformed memory geometry are rejected before RTL state is mutated.
    pub fn prepare(
        state: &TopologyWithRtl,
        task_name: &str,
        mmap_conns: BTreeMap<String, MMapConnection>,
    ) -> Result<Self, CodegenError> {
        let is_top_task = task_name == state.design.top;

        let task = &state.data_design().tasks[task_name];
        // Reject colliding RTL identifiers and keep each invocation under
        // its original name for the floorplan and controller.
        let mut instance_names = BTreeMap::new();
        for (child_name, index, instance) in task.invocations() {
            let logical_name = instance.canonical_name(child_name, index);
            let rtl_name = sanitize_identifier_name(&logical_name);
            let binding = (logical_name.to_string(), (child_name, instance));
            if let Some((previous, _)) = instance_names.insert(rtl_name.clone(), binding) {
                return Err(CodegenError::InvalidChildInstanceNames(format!(
                    "task `{task_name}`: `{previous}` and `{logical_name}` both \
                     produce RTL identifier `{rtl_name}`"
                )));
            }
        }

        // A local controller can use the RTL header when declarations are
        // absent. A present declaration must agree before any module is edited.
        for binding in state.data_design().bindings(task) {
            if let Some(port) = binding
                .port
                .filter(|p| binding.argument.cat.is_scalar() && !p.cat.is_scalar())
            {
                let child = binding.invocation.0;
                let name = binding.port_name;
                return Err(tapa_ir::ParseError::Schema {
                    path: format!("tasks.{task_name}.tasks.{child}.args.{name}"),
                    message: format!(
                        "a scalar argument cannot bind the `{}` port `{child}.{name}`",
                        port.cat.as_str()
                    ),
                }
                .into());
            }
        }

        let (mut instances, children): (Vec<_>, BTreeMap<_, _>) =
            instance_names.into_iter().unzip();
        if let Some(projection) = state.flat_projection.as_ref().filter(|_| is_top_task) {
            for scope in projection.occurrences.iter().skip(1) {
                if scope.flat_endpoint.is_none() {
                    instances.push(sanitize_identifier_name(&scope.global_name));
                }
            }
        }
        let wire_prefix = child_wire_prefix(task, state.module_map.get(task_name), &instances);

        // Reject malformed memory geometry before mutating any RTL state.
        for conn in mmap_conns.values() {
            crate::m_axi::validate_mmap_connection(conn)?;
        }
        let (axi_pipeline_plan, stream_levels) = match &state.floorplan {
            Some(floorplan) if is_top_task => (
                Some(DirectAxiPipelinePlan::from_floorplan(
                    state.catalog_direct_interfaces(task_name, &mmap_conns)?,
                    floorplan,
                )?),
                fifos::stream_crossings(state.data_design(), floorplan)?,
            ),
            _ => (None, BTreeMap::new()),
        };
        let control_plan = if is_top_task {
            DistributedControlPlan::from_floorplan(state, children, &mmap_conns, &wire_prefix)?
        } else {
            None
        };

        Ok(Self {
            rings: if is_top_task {
                state.data_design().rings()
            } else {
                Vec::new()
            },
            wire_prefix,
            mmap_conns,
            stream_levels,
            axi_pipeline_plan,
            control_plan,
            top_instantiates_control_s_axi: is_top_task && state.top_instantiates_control_s_axi(),
        })
    }
}

/// The task owns its existing declarations. Escape the child wires together
/// so the same distinction applies to local FSMs, retained scopes and leaves.
fn child_wire_prefix(task: &Task, module: Option<&MutableModule>, instances: &[String]) -> String {
    let mut reserved: BTreeSet<_> = task
        .ports
        .iter()
        .map(|port| sanitize_array_name(&port.name))
        .chain(task.fifos.keys().map(|name| sanitize_array_name(name)))
        .collect();
    if let Some(module) = module {
        reserved.extend(module.inner.ports.iter().map(|p| p.name.clone()));
        reserved.extend(module.inner.signals.iter().map(|s| s.name.clone()));
        reserved.extend(module.inner.parameters.iter().map(|p| p.name.clone()));
    }
    let occupied = |prefix: &str| {
        reserved
            .range::<str, _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|name| name.starts_with(prefix))
    };
    if !instances.iter().any(|name| occupied(&format!("{name}__"))) {
        return String::new();
    }
    let mut prefix = "__tapa_child_".to_owned();
    while occupied(&prefix) || instances.iter().any(|name| name.starts_with(&prefix)) {
        prefix.push('_');
    }
    prefix
}

/// One controller owns a task's launches and completions throughout wiring.
enum TaskControl<'a> {
    Local(&'a mut MutableModule),
    Distributed(&'a DistributedControlPlan),
}

/// Instrument one upper task in emission order. Distributed control owns
/// the handshake in place of a per-task FSM. Both consume the completion
/// signals produced by the child wiring.
pub fn instrument_task(
    ctx: &mut DesignPassCtx<'_>,
    name: &str,
    inputs: &TaskStageInputs,
) -> Result<(), CodegenError> {
    let task = &ctx.design.tasks[name];
    let control = inputs.control_plan.as_ref();
    if let Some(module) = ctx.modules.get_mut(name) {
        cleanup::cleanup_hls_artifacts(module, control.is_some())?;
        if name == ctx.design.top {
            module
                .inner
                .ports
                .retain(|pin| !tapa_rtl::module::is_input_peek_port(task, &pin.name));
        } else {
            frames::thread_views(ctx.design, module, task)?;
        }
    }
    let mut control = match control {
        Some(plan) => TaskControl::Distributed(plan),
        None => TaskControl::Local(crate::program::create_fsm_module(ctx.fsms, name)?),
    };

    let is_done =
        children::generate_child_signals(ctx.design, ctx.modules, &mut control, name, inputs)?;
    let ring_channels = fifos::instantiate_fifos(
        ctx.design,
        ctx.modules,
        name,
        ctx.floorplanned,
        &inputs.stream_levels,
    )?;
    let mut module = ctx.modules.get_mut(name);
    rings::instantiate_rings(task, &inputs.rings, module.as_deref_mut(), &ring_channels)?;
    m_axi::add_m_axi_and_crossbars(
        module.as_deref_mut(),
        &mut ctx.artifacts,
        &inputs.mmap_conns,
    )?;
    if let (Some(plan), Some(module)) = (&inputs.axi_pipeline_plan, module.as_deref_mut()) {
        plan.instantiate(module)?;
    }
    match control {
        TaskControl::Distributed(plan) => {
            if let Some(module) = module.as_deref_mut() {
                plan.instantiate_global(module, &is_done, &inputs.rings)?;
            }
        }
        TaskControl::Local(fsm) => crate::program::apply_global_fsm(fsm, &is_done)?,
    }
    if let Some(module) = module.filter(|_| inputs.top_instantiates_control_s_axi) {
        s_axi::instantiate_top_control_s_axi(name, task, module)?;
    }
    Ok(())
}

/// Check the physical FIFO capacity before emitting a handshake pipeline.
fn handshake_level(
    route: &tapa_ir::PipelineRoute,
    depth: u32,
    describe: impl Fn() -> String,
) -> Result<u32, CodegenError> {
    validate_body_regions(&route.route, &route.reg_regions, &describe)?;
    let level = route
        .body_level()
        .ok_or_else(|| invalid_floorplan(format!("{} Body level exceeds u32", describe())))?;
    tapa_ir::floorplan::handshake_tail_depth(depth, level)
        .ok_or_else(|| invalid_floorplan(format!("{} Tail depth overflows u32", describe())))?;
    Ok(level)
}

/// A Body cell must be assigned to a slot on its own path.
fn validate_body_regions(
    path: &[Slot],
    regions: &[Slot],
    describe: impl Fn() -> String,
) -> Result<(), CodegenError> {
    if let Some(&region) = regions.iter().find(|region| !path.contains(region)) {
        return Err(invalid_floorplan(format!(
            "{} Body region `{}` is not on its route",
            describe(),
            tapa_ir::floorplan::slot_tag(region),
        )));
    }
    Ok(())
}

/// Routed channels must span at least one hop.
fn route_endpoints(
    path: &[Slot],
    describe: impl Fn() -> String,
) -> Result<(Slot, Slot), CodegenError> {
    match path {
        [source, .., destination] => Ok((*source, *destination)),
        _ => Err(invalid_floorplan(format!(
            "{} route must cross at least two slots",
            describe()
        ))),
    }
}

/// A floorplan-consistency failure, shared by the placement-reading passes.
fn invalid_floorplan(detail: impl Into<String>) -> CodegenError {
    CodegenError::InvalidFloorplan(detail.into())
}

/// The optional AXI address-channel outputs (AW/AR LOCK/CACHE/PROT/QOS) and
/// the constants they tie off to, keyed by lowercase signal stem; use sites
/// adjust the case to their port spelling.
const OPTIONAL_AXI_ADDRESS_PORTS: [(&str, &str); 8] = [
    ("awlock", "1'b0"),
    ("awcache", "4'b0011"),
    ("awprot", "3'b000"),
    ("awqos", "4'b0000"),
    ("arlock", "1'b0"),
    ("arcache", "4'b0011"),
    ("arprot", "3'b000"),
    ("arqos", "4'b0000"),
];

/// Resolve the declarations used for both memory offsets and scalar widths.
/// An invocation containing only streams carries no control fields.
fn control_arguments<'a>(
    child: Option<&'a Task>,
    args: &'a BTreeMap<String, Arg>,
) -> impl Iterator<Item = (&'a str, &'a Arg, Option<&'a tapa_ir::Port>)> {
    let mut index = None;
    args.iter()
        .filter(|(_, arg)| !arg.cat.is_stream())
        .map(move |(name, arg)| {
            let declaration = child.and_then(|task| {
                let lookup = index.get_or_insert_with(|| task.indexed_ports());
                lookup(name)
            });
            (name.as_str(), arg, declaration)
        })
}

/// A control argument comes either from this module's physical connections
/// or from the forwarding registers of a retained upper-task invocation.
#[derive(Clone, Copy)]
enum ControlSource<'a> {
    Parent(&'a BTreeMap<String, MMapConnection>),
    Scope { instance: &'a str, task: &'a Task },
}

impl ControlSource<'_> {
    /// The local FSM and distributed Launch bundle carry the same scalars
    /// and base addresses. Streams have no control payload.
    fn signals(
        self,
        declaration: Option<&tapa_ir::Port>,
        instance: &str,
        port: &str,
        arg: &Arg,
    ) -> Result<Vec<(String, Expr)>, CodegenError> {
        if arg.cat.is_scalar() {
            let driver = match &arg.arg {
                ArgSource::Literal(value) => Expr::lit(value.to_string()),
                ArgSource::Name(name) => {
                    let name = sanitize_array_name(name);
                    Expr::ident(match self {
                        Self::Parent(_) => name,
                        Self::Scope { instance, .. } => format!("{instance}__{name}"),
                    })
                }
            };
            return Ok(vec![(format!("{instance}__{port}"), driver)]);
        }
        let Some(parent) = arg.name().filter(|_| arg.cat.is_mmap_like()) else {
            return Ok(Vec::new());
        };
        crate::rtl_state::child_memory_channels(declaration.and_then(|port| port.chan_count))
            .map(|channel| {
                Ok((
                    child_offset_wire(instance, &child_memory_interface(port, channel)),
                    self.offset(parent, declaration, channel)?,
                ))
            })
            .collect()
    }

    /// A child hmap receives each channel's base, while a single mmap
    /// addressing the whole hmap always starts at zero.
    fn offset(
        self,
        parent: &str,
        port: Option<&tapa_ir::Port>,
        channel: Option<u32>,
    ) -> Result<Expr, CodegenError> {
        match self {
            Self::Scope { instance, task } => {
                if channel.is_none() && task.port(parent).is_some_and(|p| p.chan_count.is_some()) {
                    return Ok(Expr::lit("64'd0"));
                }
                Ok(Expr::ident(child_offset_wire(
                    instance,
                    &child_memory_interface(parent, channel),
                )))
            }
            Self::Parent(connections) => {
                let geometry = match (connections.get(parent), port) {
                    (Some(connection), _) => Some(connection.geometry),
                    // An unused upper hmap has no physical connection after
                    // flattening, but still has logical control registers.
                    (None, Some(port)) if port.chan_count.is_some() => {
                        Some(MMapConnection::axi_geometry(
                            format_args!("hmap `{parent}`"),
                            port.width,
                            port.chan_count,
                            port.chan_size,
                        )?)
                    }
                    _ => None,
                };
                match geometry.and_then(MemoryGeometry::channel_addr_width) {
                    Some(width) => Ok(m_axi::channel_base(channel.unwrap_or(0), width)),
                    None => Ok(Expr::ident(format!(
                        "{}_offset",
                        sanitize_array_name(parent)
                    ))),
                }
            }
        }
    }
}

/// Connect a named pin to its identically named parent signal.
fn passthrough(name: impl Into<String>) -> PortArg {
    let name = name.into();
    PortArg::signal(name.clone(), name)
}

/// A missing endpoint drives zero and leaves its peer's outputs open.
fn idle_stream_pin(pin: &tapa_protocol::StreamPort, driver: tapa_protocol::PortDir) -> Expr {
    if pin.direction != driver {
        Expr::lit("")
    } else if pin.is_data {
        Expr::lit("'d0")
    } else {
        Expr::lit("1'b0")
    }
}

/// Resolve stream peek ports for both child wiring and upper port replacement.
/// HLS puts the index before or after `_peek`. The usual stream lookup also
/// handles scalar infixes and one-channel arrays that drop the index.
fn resolve_peek_port_name(module: &VerilogModule, name: &str, suffix: &str) -> Option<String> {
    if let Some((base, index, tail)) = tapa_ir::port::array_parts(name) {
        let candidate = format!("{base}_peek_{index}{tail}{suffix}");
        if module.find_port(&candidate).is_some() {
            return Some(candidate);
        }
    }
    module
        .get_port_of(name, &format!("_peek{suffix}"))
        .map(|p| p.name.clone())
}

/// The child's M-AXI interface through which its port `port` reaches
/// memory, or channel `channel` of it for an upper task's hmap port
/// (`rtl_state::child_memory_channels`): an `mmaps` region's port is an
/// array element (`m[0]`), which Verilog spells `m_0`, and channel `i` of
/// the hmap port `g` is `g_i`.
fn child_memory_interface(port: &str, channel: Option<u32>) -> String {
    let port = sanitize_array_name(port);
    match channel {
        Some(channel) => format!("{port}_{channel}"),
        None => port,
    }
}

/// The wire carrying the base address of that interface of `instance`.
fn child_offset_wire(instance: &str, interface: &str) -> String {
    format!("{instance}__{interface}_offset")
}
