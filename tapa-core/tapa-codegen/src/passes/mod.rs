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

use tapa_ir::floorplan::Coor;
use tapa_ir::{Arg, SynthTarget, Task};
use tapa_rtl::builder::Expr;
use tapa_rtl::module::sanitize_array_name;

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

/// A crossbar slave: `(parent_arg, child_task, inst_idx, child_port,
/// channel)`, the channel of an upper child's hmap port
/// (`MMapSlave::channel`). Each port of a task taking one memory through
/// several is a slave of its own.
type SlaveKey = (String, String, usize, String, Option<u32>);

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
    /// Crossbar slave indices for crossbar-connected mmaps.
    mmap_slave_map: BTreeMap<SlaveKey, usize>,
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
    pub fn prepare(state: &TopologyWithRtl, task_name: &str) -> Result<Self, CodegenError> {
        let is_top_task = task_name == state.design.top;

        let mut instance_names = BTreeMap::new();
        for (child_name, instances) in &state.data_design().tasks[task_name].tasks {
            for (index, instance) in instances.iter().enumerate() {
                let logical_name = instance.canonical_name(child_name, index);
                let rtl_name = tapa_rtl::module::sanitize_identifier_name(&logical_name);
                if let Some(previous) =
                    instance_names.insert(rtl_name.clone(), logical_name.clone())
                {
                    return Err(CodegenError::InvalidChildInstanceNames(format!(
                        "task `{task_name}`: `{previous}` and `{logical_name}` both \
                         produce RTL identifier `{rtl_name}`"
                    )));
                }
            }
        }

        // Reject malformed memory geometry before mutating any RTL state.
        let mmap_conns = state.aggregate_mmap_connections(task_name)?;
        for conn in mmap_conns.values() {
            crate::m_axi::validate_mmap_connection(conn)?;
        }
        let axi_pipeline_plan = if is_top_task {
            state
                .floorplan
                .as_ref()
                .map(|floorplan| {
                    DirectAxiPipelinePlan::from_floorplan(
                        state.direct_mmap_interfaces(task_name)?,
                        floorplan,
                    )
                })
                .transpose()?
        } else {
            None
        };
        let control_plan = if is_top_task {
            DistributedControlPlan::from_floorplan(state, task_name, &mmap_conns)?
        } else {
            None
        };

        // Pre-compute M-AXI slave indices for crossbar-connected mmaps
        let mut mmap_slave_map: BTreeMap<SlaveKey, usize> = BTreeMap::new();
        for conn in mmap_conns.values() {
            if crate::m_axi::needs_crossbar(conn) {
                for (slave_idx, slave) in conn.slaves.iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation, reason = "index fits")]
                    let idx_usize = slave.inst_idx as usize;
                    mmap_slave_map.insert(
                        (
                            conn.arg_name.clone(),
                            slave.task.clone(),
                            idx_usize,
                            slave.port.clone(),
                            slave.channel,
                        ),
                        slave_idx,
                    );
                }
            }
        }

        Ok(Self {
            is_top_task,
            mmap_conns,
            mmap_slave_map,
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
    if control.is_none() {
        ctx.fsms.create_fsm_module(name)?;
    }

    let is_done = children::generate_child_signals(
        ctx.design,
        &mut ctx.modules,
        &mut ctx.fsms,
        name,
        inputs,
    )?;
    fifos::instantiate_fifos(ctx.design, &mut ctx.modules, name)?;
    fifos::connect_fifos(ctx.design, &mut ctx.modules, name)?;
    if inputs.is_top_task {
        rings::instantiate_rings(ctx.design, &mut ctx.modules, name)?;
    }

    m_axi::add_m_axi_and_crossbars(&mut ctx.modules, &mut ctx.outputs, name, &inputs.mmap_conns);
    if let Some(plan) = &inputs.axi_pipeline_plan {
        plan.instantiate(&mut ctx.modules, name)?;
    }
    if let Some(plan) = control {
        plan.instantiate_global(&mut ctx.modules, name, &is_done)?;
    } else if let Some(fsm) = ctx.fsms.get_mut(name) {
        crate::program::apply_global_fsm(fsm, &is_done);
    }
    if inputs.top_instantiates_control_s_axi {
        s_axi::instantiate_top_control_s_axi(ctx.design, &mut ctx.modules, name);
    }
    Ok(())
}

/// The (`dl_x`, `dl_y`) slot of an atomic-region name, when it parses.
fn parse_atomic_region(region: &str) -> Option<(u32, u32)> {
    Coor::from_atomic_region_name(region).map(|coor| (coor.dl_x, coor.dl_y))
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

/// The control wires and drivers for one instance argument. Both the
/// local FSM and a distributed Launch bundle carry scalar values and one
/// base address per M-AXI interface. Streams have no control payload.
fn control_signals(
    child: Option<&Task>,
    instance: &str,
    port: &str,
    arg: &Arg,
    connections: &BTreeMap<String, MMapConnection>,
) -> Vec<(String, Expr)> {
    if arg.cat.is_scalar() {
        return vec![(format!("{instance}__{port}"), scalar_driver(&arg.arg))];
    }
    let Some(parent) = arg.name().filter(|_| arg.cat.is_mmap_like()) else {
        return Vec::new();
    };
    let declaration = child.and_then(|task| task.ports.iter().find(|p| p.name == port));
    crate::rtl_state::child_memory_channels(declaration)
        .map(|channel| {
            (
                child_offset_wire(instance, port, channel),
                child_offset_source(parent, channel, connections),
            )
        })
        .collect()
}

/// The driver expression for a scalar argument binding: a scalar is the one
/// binding that can be a constant rather than a parent wire; this is where
/// the constant becomes Verilog.
fn scalar_driver(source: &tapa_ir::ArgSource) -> Expr {
    match source {
        tapa_ir::ArgSource::Name(name) => Expr::ident(sanitize_array_name(name)),
        tapa_ir::ArgSource::Literal(value) => Expr::lit(value.to_string()),
    }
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
fn child_offset_wire(instance: &str, port: &str, channel: Option<u32>) -> String {
    format!(
        "{instance}__{}_offset",
        child_memory_interface(port, channel)
    )
}

/// What drives that wire for a port bound to `parent`: the parent's own
/// base address of it, or, for channel `i` of an upper task's hmap port,
/// where that channel starts in the hmap the parent's tasks address from 0.
fn child_offset_source(
    parent: &str,
    channel: Option<u32>,
    mmap_connections: &BTreeMap<String, MMapConnection>,
) -> Expr {
    let Some(channel) = channel else {
        return mmap_offset_source(parent, mmap_connections);
    };
    let width = mmap_connections
        .get(parent)
        .and_then(|connection| connection.geometry.channel_addr_width())
        .expect("graph validation binds an hmap port to an hmap of its shape");
    Expr::lit(format!("64'd{}", u64::from(channel) << width))
}

/// The offset source for a direct-mmap argument bound to `parent`: the
/// parent's `<arg>_offset` wire, or `64'd0` for hmap connections.
fn mmap_offset_source(parent: &str, mmap_connections: &BTreeMap<String, MMapConnection>) -> Expr {
    let parent_name = sanitize_array_name(parent);
    match mmap_connections.get(parent) {
        Some(connection) if connection.geometry.is_hmap() => Expr::lit("64'd0"),
        _ => Expr::ident(format!("{parent_name}_offset")),
    }
}

/// An explicit Verilog range for a vector. Single-bit signals are scalar.
fn bit_range(width: u32) -> Option<tapa_rtl::port::Width> {
    (width > 1).then(|| tapa_rtl::port::Width {
        msb: vec![(width - 1).to_string()],
        lsb: vec!["0".to_owned()],
    })
}

fn width_wire(name: &str, width: u32) -> tapa_rtl::signal::Signal {
    tapa_rtl::signal::Signal {
        width: bit_range(width),
        ..tapa_rtl::mutation::wire(name)
    }
}
