//! The typed pass pipeline. The driver prepares and validates each task's
//! inputs before mutation, then splits the state into disjoint borrow views
//! for the passes. Only staging and the view constructor need the whole state.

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

use std::collections::BTreeMap;

use tapa_ir::floorplan::Slot;
use tapa_ir::{Arg, ArgSource, MemoryGeometry, SynthTarget, Task};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::VerilogModule;

use self::axi_pipeline::DirectAxiPipelinePlan;
use self::distributed_control::DistributedControlPlan;
use crate::error::CodegenError;
use crate::rtl_state::{MMapConnection, TopologyWithRtl};
use crate::state::views::{DesignView, FsmTable, ModuleTable, OutputSet};

/// Context handed to each design-scope pass: the narrowed per-concern views
/// built from the state's disjoint fields. Pass bodies never see the whole
/// `TopologyWithRtl`.
pub struct DesignPassCtx<'a> {
    /// Read access to the design model.
    pub design: DesignView<'a>,
    /// Mutable access to the attached HLS module table.
    pub modules: ModuleTable<'a>,
    /// Mutable access to the per-task FSM module table.
    pub fsms: FsmTable<'a>,
    /// Mutable access to the emitted-file outputs.
    pub outputs: OutputSet<'a>,
}

impl<'a> DesignPassCtx<'a> {
    pub(crate) fn new(state: &'a mut TopologyWithRtl) -> Self {
        Self {
            design: DesignView::new(
                state
                    .flat_projection
                    .as_ref()
                    .map_or(&state.design, |projection| &projection.flat),
                state.floorplan.as_ref(),
            ),
            modules: ModuleTable::new(&mut state.module_map),
            fsms: FsmTable::new(&mut state.fsm_modules),
            outputs: OutputSet::new(&mut state.generated_files, &mut state.template_files),
        }
    }
}

/// Precomputed per-task inputs the pass group consumes.
///
/// Everything here is a pure function of the design/floorplan state as it
/// stands when the task's group starts, so computing it up front preserves
/// the validate-before-mutation ordering.
pub struct TaskStageInputs {
    /// Whether this task is the design's top task.
    is_top_task: bool,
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

        let mut instance_names = BTreeMap::new();
        for (child_name, index, instance) in state.data_design().tasks[task_name].invocations() {
            let logical_name = instance.canonical_name(child_name, index);
            let rtl_name = tapa_rtl::module::sanitize_identifier_name(&logical_name);
            if let Some(previous) = instance_names.insert(rtl_name.clone(), logical_name.clone()) {
                return Err(CodegenError::InvalidChildInstanceNames(format!(
                    "task `{task_name}`: `{previous}` and `{logical_name}` both \
                     produce RTL identifier `{rtl_name}`"
                )));
            }
        }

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
            DistributedControlPlan::from_floorplan(state, task_name, &mmap_conns)?
        } else {
            None
        };

        Ok(Self {
            is_top_task,
            mmap_conns,
            stream_levels,
            axi_pipeline_plan,
            control_plan,
            top_instantiates_control_s_axi: is_top_task && state.top_instantiates_control_s_axi(),
        })
    }
}

/// Design pass: build the authoritative port-only shells for
/// `Ignore`-synthesized tasks into `module_map`.
pub fn ignore_task_shells(ctx: &mut DesignPassCtx<'_>) -> Result<(), CodegenError> {
    // Ignored tasks have no HLS result to attach. Build their
    // authoritative port-only shell from topology so parents can resolve
    // the module while the user authors the replacement RTL.
    let design = ctx.design.design();
    for (task_name, task) in &design.tasks {
        if task.synth != SynthTarget::Ignore {
            continue;
        }
        let source = crate::template::render_task_template(task_name, task);
        let module = tapa_rtl::VerilogModule::parse(&source)?;
        ctx.modules.insert(
            task_name.clone(),
            tapa_rtl::mutation::MutableModule::from_parsed(module),
        );
    }
    Ok(())
}

/// One controller owns a task's launches and completions throughout wiring.
enum TaskControl<'a> {
    Local(&'a mut tapa_rtl::mutation::MutableModule),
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
    let control = inputs.control_plan.as_ref();
    cleanup::cleanup_hls_artifacts(
        ctx.design,
        &mut ctx.modules,
        name,
        inputs.is_top_task,
        control,
    );
    if !inputs.is_top_task {
        frames::thread_views(ctx.design.design(), &mut ctx.modules, name);
    }
    let mut control = match control {
        Some(plan) => TaskControl::Distributed(plan),
        None => TaskControl::Local(ctx.fsms.create_fsm_module(name)?),
    };

    let is_done =
        children::generate_child_signals(ctx.design, &mut ctx.modules, &mut control, name, inputs)?;
    let channels =
        fifos::instantiate_fifos(ctx.design, &mut ctx.modules, name, &inputs.stream_levels)?;
    fifos::connect_fifos(ctx.design, &mut ctx.modules, name, &channels)?;
    if inputs.is_top_task {
        rings::instantiate_rings(ctx.design, &mut ctx.modules, name, &channels)?;
    }

    m_axi::add_m_axi_and_crossbars(&mut ctx.modules, &mut ctx.outputs, name, &inputs.mmap_conns);
    if let Some(plan) = &inputs.axi_pipeline_plan {
        plan.instantiate(&mut ctx.modules, name)?;
    }
    match control {
        TaskControl::Distributed(plan) => {
            plan.instantiate_global(&mut ctx.modules, name, &is_done)?;
        }
        TaskControl::Local(fsm) => crate::program::apply_global_fsm(fsm, &is_done)?,
    }
    if inputs.top_instantiates_control_s_axi {
        s_axi::instantiate_top_control_s_axi(ctx.design, &mut ctx.modules, name);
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
        child: Option<&Task>,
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
        let declaration = child.and_then(|task| task.port(port));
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
    PortArg::new(name.clone(), Expr::ident(name))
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

/// An explicit Verilog range for a vector. Single-bit signals are scalar.
fn bit_range(width: u32) -> Option<Width> {
    (width > 1).then(|| Width {
        msb: vec![(width - 1).to_string()],
        lsb: vec!["0".to_owned()],
    })
}

pub fn port_with_width(name: impl Into<String>, direction: Direction, width: u32) -> Port {
    Port {
        name: name.into(),
        direction,
        width: bit_range(width),
    }
}

fn width_wire(name: &str, width: u32) -> tapa_rtl::signal::Signal {
    tapa_rtl::signal::Signal {
        width: bit_range(width),
        ..tapa_rtl::mutation::wire(name)
    }
}
