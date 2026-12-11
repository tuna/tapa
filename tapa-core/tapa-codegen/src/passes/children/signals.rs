//! Child instance signal and wiring generation: the per-task
//! `generate_child_signals` stage and its pipeline helpers.

use std::collections::BTreeMap;

use tapa_ir::port::ArgCategory;
use tapa_ir::Arg;
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{ContinuousAssign, Expr};

use super::fsm::{
    generate_autorun_start, generate_child_fsm, generate_is_done_assign, generate_start_assign,
};
use super::instance::{ChildInstance, ChildMmapBinding, ChildMmapBindings};
use crate::instance_signals::InstanceSignals;
use crate::passes::async_mmap;
use crate::passes::{
    child_offset_source, child_offset_wire, distributed_control, scalar_driver, TaskStageInputs,
};
use crate::rtl_state::child_memory_channels;
use crate::state::views::{DesignView, FsmTable, ModuleTable};
use crate::{m_axi, program};

/// Staging context for the per-task child-signal stage.
///
/// Bundles the three narrowed state views with the task identity, the
/// driver-staged plans/bindings, and the accumulators (parent FIFO names,
/// `is_done` nets, FSM instantiation portargs) that the split stage
/// functions thread through.
struct ChildStageCtx<'ctx, 'a> {
    /// Read access to the design model.
    design: DesignView<'ctx>,
    /// Mutable access to the attached HLS module table.
    modules: &'a mut ModuleTable<'ctx>,
    /// Mutable access to the per-task FSM module table.
    fsms: &'a mut FsmTable<'ctx>,
    /// The upper-level task currently being instrumented.
    task_name: &'a str,
    /// The task's validated plans and mmap bindings.
    inputs: &'a TaskStageInputs,
    /// `is_done` nets accumulated per non-autorun instance, in instance order.
    is_done_signals: Vec<String>,
    /// FSM module instantiation portargs, in per-instance emission order.
    fsm_portargs: Vec<tapa_rtl::builder::PortArg>,
}

/// Generate child instance signals, FSM/autorun logic, and actual child module instances.
///
/// FSM/start logic goes into the FSM module (not the parent task module).
/// The FSM module is then instantiated into the parent task module.
pub fn generate_child_signals<'ctx>(
    design: DesignView<'ctx>,
    modules: &mut ModuleTable<'ctx>,
    fsms: &mut FsmTable<'ctx>,
    task_name: &str,
    inputs: &TaskStageInputs,
) -> Result<Vec<String>, crate::error::CodegenError> {
    let mut stage = ChildStageCtx {
        design,
        modules,
        fsms,
        task_name,
        inputs,
        is_done_signals: Vec::new(),
        fsm_portargs: Vec::new(),
    };
    let design = stage.design.design();
    let task = &design.tasks[stage.task_name];
    for (child_name, instances) in &task.tasks {
        for (idx, instance) in instances.iter().enumerate() {
            let name = instance.canonical_name(child_name, idx);
            let sig = InstanceSignals::new(
                tapa_rtl::module::sanitize_identifier_name(&name),
                instance.step < 0,
            );
            let inst = ChildInstance {
                child_name,
                logical_inst_name: &name,
                sig: &sig,
                args: &instance.args,
            };
            wire_child_instance(&mut stage, &inst, idx)?;
        }
    }

    // An output ring holds the top's done until its frames are in memory;
    // the ring pass declares and drives the net. A distributed control plan
    // gates its root controller's done on the net itself.
    if stage.task_name == design.top && stage.inputs.control_plan.is_none() {
        for ring in design.rings().iter().filter(|ring| !ring.input) {
            let drained = crate::passes::rings::drained_name(&ring.port);
            stage.is_done_signals.push(drained.clone());
            if let Some(fsm_mm) = stage.fsms.get_mut(stage.task_name) {
                let _ = fsm_mm.add_port(tapa_rtl::mutation::simple_port(
                    &drained,
                    tapa_rtl::port::Direction::Input,
                ));
            }
            stage.fsm_portargs.push(tapa_rtl::builder::PortArg::new(
                &drained,
                Expr::ident(&drained),
            ));
        }
    }

    instantiate_fsm_module(&mut stage);
    Ok(stage.is_done_signals)
}

/// Wire one child instance: handshake, FSM logic, pipelines, mmap, instance.
fn wire_child_instance(
    stage: &mut ChildStageCtx<'_, '_>,
    inst: &ChildInstance<'_>,
    idx: usize,
) -> Result<(), crate::error::CodegenError> {
    declare_parent_handshake_wires(stage, inst.sig);
    register_fsm_handshake_ports(stage, inst.sig);
    add_fsm_control_logic(stage, inst.sig);
    if let Some(plan) = &stage.inputs.control_plan {
        plan.instantiate_child(
            stage.modules,
            stage.task_name,
            inst.logical_inst_name,
            inst.sig,
        )?;
    } else {
        pipeline_instance_signals(stage, inst.child_name, inst.sig.instance_name(), inst.args);
    }
    let mmap_bindings = build_mmap_bindings(stage, inst, idx);
    let (reset_n, bridge_reset) =
        instance_reset_exprs(stage.inputs.control_plan.is_some(), inst.logical_inst_name);
    add_async_mmap_bridges(stage, inst, &mmap_bindings, &bridge_reset);
    add_child_instance(stage, inst, &mmap_bindings, reset_n);
    Ok(())
}

/// Declare the parent-side handshake wires for one child instance.
fn declare_parent_handshake_wires(stage: &mut ChildStageCtx<'_, '_>, sig: &InstanceSignals) {
    // Parent task module: only declare handshake WIRES (not state regs)
    // The parent sees start/done/idle/ready/is_done as wires connected to FSM
    // ports; a detached child's controller sees only its start and ready.
    if let Some(mm) = stage.modules.get_mut(stage.task_name) {
        if sig.is_autorun() {
            for name in [sig.start_name(), sig.ready_name()] {
                let _ = mm.add_signal(tapa_rtl::mutation::wire(name));
            }
        } else if stage.inputs.control_plan.is_some() {
            for name in [
                sig.start_name(),
                sig.done_name(),
                sig.idle_name(),
                sig.ready_name(),
                sig.is_done_name(),
            ] {
                let _ = mm.add_signal(tapa_rtl::mutation::wire(name));
            }
        } else {
            for signal in sig.all_signals() {
                let _ = mm.add_signal(signal);
            }
        }
    }
}

/// Register FSM handshake ports and instantiation portargs for one child.
///
/// Also registers the `is_done` output port (and its portarg) for
/// non-autorun instances. Called for every instance; the port/portarg
/// mutations are skipped when a distributed control plan owns the wiring.
fn register_fsm_handshake_ports(stage: &mut ChildStageCtx<'_, '_>, sig: &InstanceSignals) {
    if stage.inputs.control_plan.is_none() {
        // FSM module interface: add handshake ports, and build the FSM module
        // instantiation portargs using child-specific port names.
        // FSM module ports are child-specific (e.g., child_0__ap_start),
        // parent wires have the same names — so both sides match.
        for port in sig.fsm_ports() {
            let portarg = tapa_rtl::builder::PortArg::new(&port.name, Expr::ident(&port.name));
            if let Some(fsm_mm) = stage.fsms.get_mut(stage.task_name) {
                let _ = fsm_mm.add_port(port);
            }
            stage.fsm_portargs.push(portarg);
        }
    }

    if !sig.is_autorun() {
        stage.is_done_signals.push(sig.is_done_name());

        if stage.inputs.control_plan.is_none() {
            // Add is_done port to FSM module interface
            if let Some(fsm_mm) = stage.fsms.get_mut(stage.task_name) {
                let _ = fsm_mm.add_port(tapa_rtl::mutation::simple_port(
                    sig.is_done_name(),
                    tapa_rtl::port::Direction::Output,
                ));
            }
            // Add is_done portarg for FSM instantiation
            stage.fsm_portargs.push(tapa_rtl::builder::PortArg::new(
                sig.is_done_name(),
                Expr::ident(sig.is_done_name()),
            ));
        }
    }
}

/// Add the FSM/autorun start logic, owned by the per-task FSM module.
fn add_fsm_control_logic(stage: &mut ChildStageCtx<'_, '_>, sig: &InstanceSignals) {
    // FSM/autorun logic goes into the FSM MODULE
    if stage.inputs.control_plan.is_some() {
        return;
    }
    if let Some(fsm_mm) = stage.fsms.get_mut(stage.task_name) {
        for signal in sig.all_signals() {
            let _ = fsm_mm.add_signal(signal);
        }
        if sig.is_autorun() {
            fsm_mm.add_always(generate_autorun_start(sig, program::launch()));
        } else {
            // State register and FSM logic owned by FSM module
            // Use pipelined start_q/done_q from global FSM
            let start_input = Expr::ident(program::START_Q);
            let done_release = Expr::ident(program::DONE_Q);
            fsm_mm.add_always(generate_child_fsm(sig, start_input, done_release));
            // ap_start output: combinationally driven from state
            fsm_mm.add_assign(generate_start_assign(sig));
            // is_done: driven from state inside FSM module
            fsm_mm.add_assign(generate_is_done_assign(sig));
        }
    }
}

/// Declare per-instance pipeline signals for scalar and mmap arguments and
/// queue the matching FSM instantiation portargs.
///
/// Creates FSM-owned pipeline ports and parent-side wires:
/// - FSM module gets an input port for the parent arg and an output port for the pipeline signal
/// - Parent module gets a wire for the pipeline output
/// - The FSM module uses a registered pipeline (always @(posedge clk)) to
///   delay the signal by one cycle, via `add_pipeline_stage` below
fn pipeline_instance_signals(
    stage: &mut ChildStageCtx<'_, '_>,
    child_name: &str,
    inst_name: &str,
    args: &BTreeMap<String, Arg>,
) {
    for (port_name, arg) in args {
        // A scalar pipelines its value; an mmap the base address of each
        // M-AXI interface its port reaches memory through. Streams
        // contribute no pipeline stage or portargs.
        let pipelined = if arg.cat.is_scalar() {
            vec![(
                format!("{inst_name}__{port_name}"),
                scalar_driver(&arg.arg),
                resolve_child_scalar_width(stage, child_name, port_name),
            )]
        } else if arg.cat.is_mmap_like() {
            // An mmap always names a parent wire, never a constant.
            let Some(parent) = arg.name() else { continue };
            let port = stage
                .design
                .design()
                .tasks
                .get(child_name)
                .and_then(|task| task.ports.iter().find(|port| port.name == *port_name));
            child_memory_channels(port)
                .into_iter()
                .map(|channel| {
                    (
                        child_offset_wire(inst_name, port_name, channel),
                        child_offset_source(parent, channel, &stage.inputs.mmap_conns),
                        Some((
                            (tapa_protocol::AXI_ADDR_WIDTH - 1).to_string(),
                            "0".to_string(),
                        )),
                    )
                })
                .collect()
        } else {
            continue;
        };
        for (pipeline_out, driver, width) in pipelined {
            let fsm_in = format!("{pipeline_out}_in");
            add_pipeline_stage(stage, &pipeline_out, &fsm_in, width.as_ref());
            stage
                .fsm_portargs
                .push(tapa_rtl::builder::PortArg::new(&fsm_in, driver));
            stage.fsm_portargs.push(tapa_rtl::builder::PortArg::new(
                &pipeline_out,
                Expr::ident(&pipeline_out),
            ));
        }
    }
}

/// Add a registered pipeline stage: parent wire + FSM input/output ports + internal reg.
fn add_pipeline_stage(
    stage: &mut ChildStageCtx<'_, '_>,
    pipeline_out: &str,
    fsm_in_port: &str,
    width: Option<&(String, String)>, // None = 1-bit, Some((msb, lsb))
) {
    // Parent: wire for pipeline output
    if let Some(mm) = stage.modules.get_mut(stage.task_name) {
        let sig = match width {
            Some((msb, lsb)) => tapa_rtl::mutation::wide_wire(pipeline_out, msb, lsb),
            None => tapa_rtl::mutation::wire(pipeline_out),
        };
        let _ = mm.add_signal(sig);
    }

    // FSM module: input port + output port + internal _reg + registered always block
    if let Some(fsm_mm) = stage.fsms.get_mut(stage.task_name) {
        let reg_name = format!("{pipeline_out}_reg");
        let (in_port, out_port, reg_sig) = match width.as_ref() {
            Some((msb, lsb)) => (
                tapa_rtl::mutation::wide_port(
                    fsm_in_port,
                    tapa_rtl::port::Direction::Input,
                    msb,
                    lsb,
                ),
                tapa_rtl::mutation::wide_port(
                    pipeline_out,
                    tapa_rtl::port::Direction::Output,
                    msb,
                    lsb,
                ),
                tapa_rtl::mutation::wide_reg(&reg_name, msb, lsb),
            ),
            None => (
                tapa_rtl::mutation::simple_port(fsm_in_port, tapa_rtl::port::Direction::Input),
                tapa_rtl::mutation::simple_port(pipeline_out, tapa_rtl::port::Direction::Output),
                tapa_rtl::mutation::reg(&reg_name),
            ),
        };
        let _ = fsm_mm.add_port(in_port);
        let _ = fsm_mm.add_port(out_port);
        let _ = fsm_mm.add_signal(reg_sig);
        fsm_mm.add_always(tapa_rtl::builder::AlwaysBlock::posedge(
            HANDSHAKE_CLK,
            vec![tapa_rtl::builder::Statement::NonblockingAssign {
                lhs: Expr::ident(&reg_name),
                rhs: Expr::ident(fsm_in_port),
            }],
        ));
        fsm_mm.add_assign(ContinuousAssign::new(
            Expr::ident(pipeline_out),
            Expr::ident(&reg_name),
        ));
    }
}

/// Build the per-instance mmap binding map used for crossbar routing.
fn build_mmap_bindings(
    stage: &ChildStageCtx<'_, '_>,
    inst: &ChildInstance<'_>,
    idx: usize,
) -> ChildMmapBindings {
    // One per-instance binding per M-AXI interface of each mmap argument for
    // crossbar routing.
    let mut mmap_bindings = ChildMmapBindings::default();
    for (child_port, arg) in inst.args {
        if !arg.cat.is_mmap_like() {
            continue;
        }
        // An mmap always names a parent wire, never a constant.
        let Some(parent) = arg.name() else { continue };
        let port = stage
            .design
            .design()
            .tasks
            .get(inst.child_name)
            .and_then(|task| task.ports.iter().find(|port| port.name == *child_port));
        for channel in child_memory_channels(port) {
            let pipelined = stage
                .inputs
                .axi_pipeline_plan
                .as_ref()
                .filter(|_| channel.is_none())
                .and_then(|plan| {
                    plan.child_wire_prefix(&tapa_ir::AxiEndpoint {
                        instance: inst.logical_inst_name.to_owned(),
                        port: child_port.clone(),
                        top_port: parent.to_owned(),
                    })
                });
            let binding = if let Some(prefix) = pipelined {
                // The direct-interface catalog rejects shared mmaps and hmaps,
                // so pipeline plans cannot overlap crossbar routes.
                ChildMmapBinding::Pipelined {
                    wire_prefix: prefix,
                }
            } else if let Some(&slave_index) = stage.inputs.mmap_slave_map.get(&(
                parent.to_owned(),
                inst.child_name.to_owned(),
                idx,
                child_port.clone(),
                channel,
            )) {
                // This index was built from the same connection's slave list.
                let conn = &stage.inputs.mmap_conns[parent];
                ChildMmapBinding::Crossbar {
                    slave_index,
                    wire_id_width: m_axi::crossbar_slave_id_width(conn),
                    child_id_width: conn.slaves[slave_index].id_width,
                }
            } else {
                ChildMmapBinding::Direct
            };
            mmap_bindings.insert(child_port.clone(), channel, parent.to_owned(), binding);
        }
    }
    mmap_bindings
}

/// Compute the child-local reset and the async-bridge reset for one instance.
///
/// Takes the presence of a distributed control plan rather than the plan
/// itself: presence is all the choice depends on, and a plan can only be
/// built from a floorplan, which would put a whole pipeline behind a
/// two-branch decision.
fn instance_reset_exprs(distributed_control: bool, logical_inst_name: &str) -> (Expr, Expr) {
    let reset_n = if distributed_control {
        Expr::ident(
            distributed_control::DistributedControlPlan::child_reset_name(logical_inst_name),
        )
    } else {
        Expr::ident(HANDSHAKE_RST_N)
    };
    // A floorplanned async bridge is co-located with its child, so the
    // routed child reset is also its physically local reset;
    // non-floorplanned builds use the parent reset.
    let bridge_reset = if distributed_control {
        Expr::logical_not(reset_n.clone())
    } else {
        Expr::ident(HANDSHAKE_RST)
    };
    (reset_n, bridge_reset)
}

/// Build and register the floorplanned async-mmap bridge instances.
fn add_async_mmap_bridges(
    stage: &mut ChildStageCtx<'_, '_>,
    inst: &ChildInstance<'_>,
    mmap_bindings: &ChildMmapBindings,
    bridge_reset: &Expr,
) {
    for (child_port, arg) in inst.args {
        if !matches!(arg.cat, ArgCategory::AsyncMmap) {
            continue;
        }
        let Some(parent) = arg.name() else { continue };
        let Some(module) = stage.modules.get(inst.child_name) else {
            return;
        };
        let child_rtl = &module.inner;
        let active_tags = async_mmap::active_tags(child_rtl, child_port);
        if active_tags.is_empty() {
            continue;
        }
        let enabled = async_mmap::enabled_axi_directions(child_rtl, child_port, &active_tags);
        let binding = mmap_bindings.get(child_port, None);
        let m_axi_wire_prefix = binding.wire_prefix(parent);
        let upstream_m_axi_prefix = binding.upstream_wire_prefix(parent);
        let bridge_base = async_mmap::bridge_base_from_m_axi_prefix(&m_axi_wire_prefix);
        // Aggregation already derived the width with the same
        // parent-then-child port precedence.
        let data_width = stage
            .inputs
            .mmap_conns
            .get(parent)
            .map_or(64, |c| c.geometry.data_width());
        let request_width = async_mmap::request_width(child_rtl, child_port);
        let shared = matches!(binding, ChildMmapBinding::Crossbar { .. });
        // A memory several tasks share has a bridge per task, each named
        // after its crossbar slave; an unshared one keeps the name the
        // floorplan constrains.
        let instance_name =
            tapa_ir::async_mmap_bridge_instance_name(if shared { &bridge_base } else { parent });
        if let Some(mm) = stage.modules.get_mut(stage.task_name) {
            async_mmap::add_bridge_signals(
                mm,
                &bridge_base,
                &active_tags,
                data_width,
                request_width,
            );
            mm.add_instance(async_mmap::build_bridge_instance(
                &bridge_base,
                &instance_name,
                &m_axi_wire_prefix,
                &upstream_m_axi_prefix,
                &active_tags,
                enabled,
                data_width,
                request_width,
                // The M-AXI pass drives the memory's optional address
                // outputs (`m_axi::tie_optional_address_ports`).
                false,
                binding
                    .id_widths()
                    .map_or(tapa_protocol::AXI_ID_WIDTH, |(wire, _)| wire),
                bridge_reset.clone(),
            ));
        }
    }
}

/// Build the child module instance and add it to the parent task module.
fn add_child_instance(
    stage: &mut ChildStageCtx<'_, '_>,
    inst: &ChildInstance<'_>,
    mmap_bindings: &ChildMmapBindings,
    reset_n: Expr,
) {
    let graph = stage.design.design();
    let parent_fifos = &graph.tasks[stage.task_name].fifos;
    let child_rtl = stage.modules.get(inst.child_name).map(|mm| &mm.inner);
    let child_inst = inst.build(
        mmap_bindings,
        |name| parent_fifos.contains_key(name),
        |port| graph.view_frame(inst.child_name, port),
        stage.modules.get(stage.task_name).map(|mm| &mm.inner),
        child_rtl,
        reset_n,
    );
    let has_child_rtl = child_rtl.is_some();
    if let Some(mm) = stage.modules.get_mut(stage.task_name) {
        mm.add_instance(child_inst);
    }
    if has_child_rtl {
        crate::m_axi::add_crossbar_slave_id_padding(stage.modules, stage.task_name, mmap_bindings);
    }
}

/// Instantiate the per-task FSM module into the parent task module.
fn instantiate_fsm_module(stage: &mut ChildStageCtx<'_, '_>) {
    if stage.inputs.control_plan.is_some() {
        return;
    }
    // Instantiate FSM module into parent task module
    let task_name = stage.task_name;
    let fsm_module_name = format!("{task_name}_fsm");
    let mut fsm_inst_ports = vec![
        tapa_rtl::builder::PortArg::new(HANDSHAKE_CLK, Expr::ident(HANDSHAKE_CLK)),
        tapa_rtl::builder::PortArg::new(HANDSHAKE_RST_N, Expr::ident(HANDSHAKE_RST_N)),
        // Top-level handshake ports
        tapa_rtl::builder::PortArg::new(HANDSHAKE_START, Expr::ident(HANDSHAKE_START)),
        tapa_rtl::builder::PortArg::new(HANDSHAKE_DONE, Expr::ident(HANDSHAKE_DONE)),
        tapa_rtl::builder::PortArg::new(HANDSHAKE_IDLE, Expr::ident(HANDSHAKE_IDLE)),
        tapa_rtl::builder::PortArg::new(HANDSHAKE_READY, Expr::ident(HANDSHAKE_READY)),
    ];
    // Add child-specific handshake portargs (child_0__ap_start, etc.)
    fsm_inst_ports.append(&mut stage.fsm_portargs);
    let fsm_inst = tapa_rtl::builder::ModuleInstance::new(&fsm_module_name, "__tapa_fsm_unit")
        .with_ports(fsm_inst_ports);
    if let Some(mm) = stage.modules.get_mut(task_name) {
        mm.add_instance(fsm_inst);
    }
}

/// Resolve the scalar port width from the child module header or the design.
fn resolve_child_scalar_width(
    stage: &ChildStageCtx<'_, '_>,
    child_name: &str,
    port_name: &str,
) -> Option<(String, String)> {
    if let Some(module) = stage.modules.get(child_name) {
        if let Some(port) = module.inner.find_port(port_name) {
            return port.width.as_ref().map(|width| {
                (
                    tapa_rtl::expression::expression_source(&width.msb),
                    tapa_rtl::expression::expression_source(&width.lsb),
                )
            });
        }
    }

    stage
        .design
        .design()
        .tasks
        .get(child_name)?
        .ports
        .iter()
        .find(|port| port.name == port_name && port.cat.is_scalar())
        .and_then(|port| {
            if port.width > 1 {
                Some(((port.width - 1).to_string(), "0".to_string()))
            } else {
                None
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_distributed_control_an_instance_uses_the_parent_resets() {
        let (reset_n, bridge_reset) = instance_reset_exprs(false, "worker_0");
        assert_eq!(reset_n.to_string(), HANDSHAKE_RST_N);
        // Active-high parent reset, not the negation of reset_n: the bridge
        // has no routed reset of its own in a non-floorplanned build.
        assert_eq!(bridge_reset.to_string(), HANDSHAKE_RST);
    }

    #[test]
    fn with_distributed_control_an_instance_uses_its_routed_reset() {
        let (reset_n, bridge_reset) = instance_reset_exprs(true, "worker_0");
        assert_eq!(
            reset_n.to_string(),
            distributed_control::DistributedControlPlan::child_reset_name("worker_0")
        );
        // The bridge is co-located with its child, so it takes the child's
        // routed reset inverted -- never the parent's. Logical `!`, not
        // bitwise `~`: the reset is one bit and the bridge wants active-high.
        assert_eq!(bridge_reset.to_string(), format!("!{reset_n}"));
        assert_ne!(bridge_reset.to_string(), HANDSHAKE_RST);
    }

    #[test]
    fn the_routed_reset_is_derived_from_the_instance_name() {
        // Two instances must not share a reset net.
        let (a, _) = instance_reset_exprs(true, "worker_0");
        let (b, _) = instance_reset_exprs(true, "worker_1");
        assert_ne!(a.to_string(), b.to_string());
    }
}
