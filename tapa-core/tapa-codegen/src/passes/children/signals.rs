//! Child instance signal and wiring generation: the per-task
//! `generate_child_signals` stage and its pipeline helpers.

use std::collections::BTreeMap;

use tapa_ir::Design;
use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::{AlwaysBlock, ContinuousAssign, Expr, PortArg, Statement};
use tapa_rtl::mutation::{reg, simple_port, wire, MutableModule};
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;

use super::fsm::{
    generate_autorun_start, generate_child_fsm, generate_is_done_assign, generate_start_assign,
};
use super::instance::{child_mmaps, ChildInstance, ChildMmaps, StreamSource};
use crate::instance_signals::{task_handshake, InstanceSignals};
use crate::passes::{
    bit_range, distributed_control, passthrough, ControlSource, TaskControl, TaskStageInputs,
};
use crate::program;
use crate::rtl_state::MMapConnection;
use crate::state::views::{DesignView, ModuleTable};

/// The parent task and connections shared by its child instances.
struct ChildStageCtx<'ctx, 'a> {
    design: &'ctx Design,
    modules: &'a mut ModuleTable<'ctx>,
    task_name: &'a str,
    mmap_conns: &'a BTreeMap<String, MMapConnection>,
    is_done_signals: Vec<String>,
    fsm_portargs: Vec<PortArg>,
}

impl ChildStageCtx<'_, '_> {
    /// The FSM interface and its parent connection use the same identifier.
    fn forward(
        &mut self,
        fsm: &mut MutableModule,
        port: Port,
    ) -> Result<(), tapa_rtl::BuilderError> {
        self.fsm_portargs.push(passthrough(&port.name));
        fsm.add_port(port)
    }
}

/// Generate child instance signals, FSM/autorun logic, and actual child module instances.
///
/// FSM/start logic goes into the FSM module (not the parent task module).
/// The FSM module is then instantiated into the parent task module.
pub fn generate_child_signals<'ctx>(
    design: DesignView<'ctx>,
    modules: &mut ModuleTable<'ctx>,
    control: &mut TaskControl<'_>,
    task_name: &str,
    inputs: &TaskStageInputs,
) -> Result<Vec<String>, crate::error::CodegenError> {
    let design = design.design();
    let mut stage = ChildStageCtx {
        design,
        modules,
        task_name,
        mmap_conns: &inputs.mmap_conns,
        is_done_signals: Vec::new(),
        fsm_portargs: Vec::new(),
    };
    let task = &design.tasks[stage.task_name];
    let mut bindings = child_mmaps(inputs);
    for (child_name, idx, instance) in task.invocations() {
        let name = instance.canonical_name(child_name, idx);
        let local;
        let sig = match control {
            TaskControl::Distributed(plan) => (*plan).signals(&name)?,
            TaskControl::Local(_) => {
                local = InstanceSignals::for_invocation(&name, instance);
                &local
            }
        };
        let inst = ChildInstance {
            child_name,
            logical_inst_name: &name,
            sig,
            args: &instance.args,
        };
        let memory = bindings.remove(name.as_ref()).unwrap_or_default();
        wire_child_instance(&mut stage, control, &inst, &memory)?;
    }

    if let TaskControl::Local(fsm) = control {
        // Output rings hold done until their frames are in memory. A
        // distributed plan gates its own root controller on these wires.
        if inputs.is_top_task {
            for ring in design.rings().iter().filter(|ring| !ring.input) {
                let drained = crate::passes::rings::drained_name(&ring.port);
                stage.is_done_signals.push(drained.clone());
                stage.forward(fsm, simple_port(drained, Direction::Input))?;
            }
        }
        if let Some(parent) = stage.modules.get_mut(task_name) {
            let ports = task_handshake()
                .map(passthrough)
                .chain(stage.fsm_portargs)
                .collect();
            parent.add_instance(
                tapa_rtl::builder::ModuleInstance::new(&fsm.inner.name, "__tapa_fsm_unit")
                    .with_ports(ports),
            );
        }
    }
    Ok(stage.is_done_signals)
}

/// Wire one child instance: handshake, FSM logic, pipelines, mmap, instance.
fn wire_child_instance(
    stage: &mut ChildStageCtx<'_, '_>,
    control: &mut TaskControl<'_>,
    inst: &ChildInstance<'_>,
    mmaps: &ChildMmaps<'_>,
) -> Result<(), crate::error::CodegenError> {
    let sig = inst.sig;
    let distributed = matches!(control, TaskControl::Distributed(_));
    if !sig.is_autorun {
        stage.is_done_signals.push(sig.is_done_name());
    }
    if let Some(parent) = stage.modules.get_mut(stage.task_name) {
        declare_parent_handshake_wires(parent, sig, distributed);
        if let TaskControl::Distributed(plan) = control {
            plan.instantiate_child(parent, inst.logical_inst_name)?;
        }
    }
    if let TaskControl::Local(fsm) = control {
        for port in sig.fsm_ports() {
            stage.forward(fsm, port)?;
        }
        if !sig.is_autorun {
            stage.forward(fsm, simple_port(sig.is_done_name(), Direction::Output))?;
        }
        add_fsm_control_logic(fsm, sig)?;
        pipeline_instance_signals(stage, fsm, inst)?;
    }
    add_child_instance(stage, inst, mmaps, distributed);
    Ok(())
}

/// Declare the parent-side handshake wires for one child instance.
fn declare_parent_handshake_wires(
    mm: &mut MutableModule,
    sig: &InstanceSignals,
    distributed: bool,
) {
    if !distributed && !sig.is_autorun {
        for signal in sig.all_signals() {
            let _ = mm.add_signal(signal);
        }
        return;
    }
    for pin in sig.handshake() {
        let _ = mm.add_signal(wire(sig.name(pin)));
    }
    if !sig.is_autorun {
        let _ = mm.add_signal(wire(sig.is_done_name()));
    }
}

fn add_fsm_control_logic(
    fsm: &mut MutableModule,
    sig: &InstanceSignals,
) -> Result<(), tapa_rtl::BuilderError> {
    for signal in sig.all_signals() {
        fsm.add_signal(signal)?;
    }
    if sig.is_autorun {
        fsm.add_always(generate_autorun_start(sig, program::launch()));
    } else {
        fsm.add_always(generate_child_fsm(
            sig,
            Expr::ident(program::START_Q),
            Expr::ident(program::DONE_Q),
        ));
        fsm.add_assign(generate_start_assign(sig));
        fsm.add_assign(generate_is_done_assign(sig));
    }
    Ok(())
}

/// Register each control value for one cycle in the FSM module.
fn pipeline_instance_signals(
    stage: &mut ChildStageCtx<'_, '_>,
    fsm: &mut MutableModule,
    inst: &ChildInstance<'_>,
) -> Result<(), crate::error::CodegenError> {
    let child = stage.design.tasks.get(inst.child_name);
    let source = ControlSource::Parent(stage.mmap_conns);
    for (port, arg) in inst.args {
        for (output, driver) in source.signals(child, inst.sig.instance_name(), port, arg)? {
            let width = if arg.cat.is_scalar() {
                resolve_child_scalar_width(stage, inst.child_name, port)
            } else {
                bit_range(tapa_protocol::AXI_ADDR_WIDTH)
            };
            add_pipeline_stage(stage, fsm, inst.sig, &output, driver, width)?;
        }
    }
    Ok(())
}

/// All four declarations use the same range, including symbolic HLS widths.
fn add_pipeline_stage(
    stage: &mut ChildStageCtx<'_, '_>,
    fsm: &mut MutableModule,
    signals: &InstanceSignals,
    output: &str,
    driver: Expr,
    width: Option<Width>,
) -> Result<(), crate::error::CodegenError> {
    let input = signals.private_name(format!("{output}_in"));
    let register = signals.private_name(format!("{output}_reg"));
    if let Some(mm) = stage.modules.get_mut(stage.task_name) {
        let _ = mm.add_signal(Signal {
            width: width.clone(),
            ..wire(output)
        });
    }
    for (name, direction) in [
        (input.as_str(), Direction::Input),
        (output, Direction::Output),
    ] {
        fsm.add_port(Port {
            name: name.to_owned(),
            direction,
            width: width.clone(),
        })?;
    }
    fsm.add_signal(Signal {
        width,
        ..reg(&register)
    })?;
    fsm.add_always(AlwaysBlock::posedge(
        HANDSHAKE_CLK,
        vec![Statement::NonblockingAssign {
            lhs: Expr::ident(&register),
            rhs: Expr::ident(&input),
        }],
    ));
    fsm.add_assign(ContinuousAssign::new(
        Expr::ident(output),
        Expr::ident(register),
    ));
    stage.fsm_portargs.push(PortArg::new(input, driver));
    stage.fsm_portargs.push(passthrough(output));
    Ok(())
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

/// Build the child module instance and add it to the parent task module.
fn add_child_instance(
    stage: &mut ChildStageCtx<'_, '_>,
    inst: &ChildInstance<'_>,
    mmaps: &ChildMmaps<'_>,
    distributed: bool,
) {
    let (reset_n, bridge_reset) = instance_reset_exprs(distributed, inst.logical_inst_name);
    let graph = stage.design;
    let Some(parent) = stage.modules.get(stage.task_name) else {
        return;
    };
    let parent_fifos = &graph.tasks[stage.task_name].fifos;
    let child_rtl = stage.modules.get(inst.child_name).map(|mm| &mm.inner);
    let (child_inst, bridges) = inst.build(
        mmaps,
        |name| {
            if parent_fifos.contains_key(name) {
                StreamSource::Fifo
            } else if stage.task_name == graph.top {
                StreamSource::Kernel(&parent.inner)
            } else {
                StreamSource::Forwarded(&parent.inner)
            }
        },
        |port| graph.view_frame(inst.child_name, port),
        child_rtl,
        reset_n,
    );
    let has_child_rtl = child_rtl.is_some();
    if let Some(mm) = stage.modules.get_mut(stage.task_name) {
        for (binding, bridge) in bridges {
            binding.add_bridge(mm, &bridge, &bridge_reset);
        }
        mm.add_instance(child_inst);
        if has_child_rtl {
            for binding in mmaps.values().flatten() {
                binding.pad_ids(mm);
            }
        }
    }
}

/// Resolve the scalar port width from the child module header or the design.
fn resolve_child_scalar_width(
    stage: &ChildStageCtx<'_, '_>,
    child_name: &str,
    port_name: &str,
) -> Option<Width> {
    if let Some(module) = stage.modules.get(child_name) {
        let module = &module.inner;
        if let Some(port) = module.find_port(port_name) {
            // A child's parameters are out of scope in the parent and FSM.
            // Preserve literal ranges and opaque HLS expressions verbatim.
            return match port.bit_width_with_parameters(&module.parameters) {
                Some(width) if port.bit_width().is_none() => bit_range(width),
                _ => port.width.clone(),
            };
        }
    }
    stage
        .design
        .tasks
        .get(child_name)?
        .port(port_name)
        .filter(|port| port.cat.is_scalar())
        .and_then(|port| bit_range(port.width))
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
