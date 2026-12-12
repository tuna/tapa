//! Child instance connections and local control wiring.

use std::collections::BTreeMap;

use tapa_ir::Design;
use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::{AlwaysBlock, Expr, PortArg, Statement};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

use super::fsm::{
    generate_autorun_start, generate_child_fsm, generate_is_done_assign, generate_start_assign,
};
use super::instance::{child_mmaps, ChildInstance, ChildMmaps, StreamSource};
use crate::instance_signals::{task_handshake, InstanceSignals};
use crate::passes::{
    control_arguments, distributed_control, passthrough, ControlSource, DirectAxiPipelinePlan,
    TaskControl,
};
use crate::program;
use crate::rtl_state::{MMapConnection, TopologyWithRtl};
use crate::state::ModuleTable;

/// The parent task and connections shared by its child instances.
pub struct ChildWiring<'a> {
    design: &'a Design,
    modules: &'a ModuleTable,
    parent: Option<&'a mut MutableModule>,
    task_name: &'a str,
    mmap_conns: &'a BTreeMap<String, MMapConnection>,
    fsm_portargs: Vec<PortArg>,
}

impl<'a> ChildWiring<'a> {
    pub fn new(
        state: &'a TopologyWithRtl,
        task_name: &'a str,
        mmap_conns: &'a BTreeMap<String, MMapConnection>,
        parent: Option<&'a mut MutableModule>,
    ) -> Self {
        Self {
            design: state.data_design(),
            modules: &state.module_map,
            parent,
            task_name,
            mmap_conns,
            fsm_portargs: Vec::new(),
        }
    }

    /// The FSM interface and its parent connection use the same identifier.
    fn forward(
        &mut self,
        fsm: &mut MutableModule,
        port: Port,
    ) -> Result<(), tapa_rtl::BuilderError> {
        self.fsm_portargs.push(passthrough(&port.name));
        fsm.add_port(port)
    }

    /// Instantiate each child and return the completion signals for the controller.
    pub fn connect(
        mut self,
        control: &mut TaskControl,
        pipelines: Option<&DirectAxiPipelinePlan>,
        rings: &[tapa_ir::Ring],
    ) -> Result<Vec<String>, crate::error::CodegenError> {
        let task = &self.design.tasks[self.task_name];
        let mut bindings = child_mmaps(self.mmap_conns, pipelines);
        let mut is_done = Vec::new();
        let mut views = self.design.indexed_view_frames();
        for (child_name, idx, instance) in task.invocations() {
            let name = instance.canonical_name(child_name, idx);
            let local;
            let (sig, local_fsm) = match control {
                TaskControl::Distributed(plan) => (
                    plan.instantiate_child(self.parent.as_deref_mut(), &name)?,
                    None,
                ),
                TaskControl::Local { fsm, wire_prefix } => {
                    local = InstanceSignals::for_invocation(&name, instance, wire_prefix);
                    (&local, Some(fsm))
                }
            };
            let inst = ChildInstance {
                child_name,
                logical_inst_name: &name,
                sig,
                args: &instance.args,
            };
            if !sig.is_autorun {
                is_done.push(sig.is_done_name());
            }
            let distributed = local_fsm.is_none();
            if let Some(fsm) = local_fsm {
                self.wire_local_child(fsm, &inst)?;
            }
            let memory = bindings.remove(name.as_ref()).unwrap_or_default();
            self.add_child_instance(&inst, &memory, distributed, |port| views(child_name, port))?;
        }

        if let TaskControl::Local { fsm, .. } = control {
            // Output rings hold done until their frames are in memory. A
            // distributed plan gates its own root controller on these wires.
            for drained in crate::passes::rings::drained_signals(rings) {
                is_done.push(drained.clone());
                self.forward(fsm, Port::new(drained, Direction::Input, None))?;
            }
            if let Some(parent) = self.parent.as_deref_mut() {
                let ports = task_handshake()
                    .map(passthrough)
                    .chain(self.fsm_portargs)
                    .collect();
                parent.add_instance(
                    tapa_rtl::builder::ModuleInstance::new(&fsm.inner.name, "__tapa_fsm_unit")
                        .with_ports(ports),
                );
            }
        }
        Ok(is_done)
    }

    /// The local FSM owns the child handshake and the scalar/offset stages.
    fn wire_local_child(
        &mut self,
        fsm: &mut MutableModule,
        inst: &ChildInstance<'_>,
    ) -> Result<(), crate::error::CodegenError> {
        let sig = inst.sig;
        if let Some(parent) = self.parent.as_deref_mut() {
            if sig.is_autorun {
                for pin in sig.handshake() {
                    parent.add_signal(Signal::new(sig.name(pin), Wire, None))?;
                }
            } else {
                for signal in sig.all_signals() {
                    parent.add_signal(signal)?;
                }
            }
        }
        for port in sig.fsm_ports() {
            self.forward(fsm, port)?;
        }
        if !sig.is_autorun {
            self.forward(fsm, Port::new(sig.is_done_name(), Direction::Output, None))?;
        }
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
        // Register each control value for one cycle in the FSM module.
        let child = self.design.tasks.get(inst.child_name);
        let source = ControlSource::Parent(self.mmap_conns);
        for (port, arg, declaration) in control_arguments(child, inst.args) {
            for (output, driver) in source.signals(declaration, inst.sig.wire_base(), port, arg)? {
                let width = if arg.cat.is_scalar() {
                    self.resolve_child_scalar_width(inst.child_name, port, declaration)
                } else {
                    Width::bits(tapa_protocol::AXI_ADDR_WIDTH)
                };
                self.add_pipeline_stage(fsm, inst.sig, &output, driver, width)?;
            }
        }
        Ok(())
    }

    /// All four declarations use the same range, including symbolic HLS widths.
    fn add_pipeline_stage(
        &mut self,
        fsm: &mut MutableModule,
        signals: &InstanceSignals,
        output: &str,
        driver: Expr,
        width: Option<Width>,
    ) -> Result<(), crate::error::CodegenError> {
        let input = signals.private_name(format!("{output}_in"));
        let register = signals.private_name(format!("{output}_reg"));
        if let Some(mm) = self.parent.as_deref_mut() {
            mm.add_signal(Signal::new(output, Wire, width.clone()))?;
        }
        for (name, direction) in [
            (input.as_str(), Direction::Input),
            (output, Direction::Output),
        ] {
            fsm.add_port(Port::new(name, direction, width.clone()))?;
        }
        fsm.add_signal(Signal::new(&register, Reg, width))?;
        fsm.add_always(AlwaysBlock::posedge(
            HANDSHAKE_CLK,
            vec![Statement::NonblockingAssign {
                lhs: Expr::ident(&register),
                rhs: Expr::ident(&input),
            }],
        ));
        fsm.drive(output, Expr::ident(register));
        self.fsm_portargs.push(PortArg::new(input, driver));
        self.fsm_portargs.push(passthrough(output));
        Ok(())
    }

    /// Build the child module instance and add it to the parent task module.
    fn add_child_instance(
        &mut self,
        inst: &ChildInstance<'_>,
        mmaps: &ChildMmaps<'_>,
        distributed: bool,
        view_frame: impl FnMut(&str) -> Option<u32>,
    ) -> Result<(), tapa_rtl::BuilderError> {
        let (reset_n, bridge_reset) = instance_reset_exprs(distributed, inst.logical_inst_name);
        let graph = self.design;
        let Some(parent) = self.parent.as_deref_mut() else {
            return Ok(());
        };
        let parent_fifos = &graph.tasks[self.task_name].fifos;
        let child_rtl = self.modules.get(inst.child_name).map(AsRef::as_ref);
        let (child_inst, bridges) = inst.build(
            mmaps,
            |name| {
                if parent_fifos.contains_key(name) {
                    StreamSource::Fifo
                } else if self.task_name == graph.top {
                    StreamSource::Kernel(&parent.inner)
                } else {
                    StreamSource::Forwarded(&parent.inner)
                }
            },
            view_frame,
            child_rtl,
            reset_n,
        );
        for (binding, bridge) in bridges {
            binding.add_bridge(parent, &bridge, &bridge_reset)?;
        }
        parent.add_instance(child_inst);
        if child_rtl.is_some() {
            for binding in mmaps.values().flatten() {
                binding.pad_ids(parent);
            }
        }
        Ok(())
    }

    /// Resolve the scalar port width from the child module header or the design.
    fn resolve_child_scalar_width(
        &self,
        child_name: &str,
        port_name: &str,
        declaration: Option<&tapa_ir::Port>,
    ) -> Option<Width> {
        if let Some(module) = self.modules.get(child_name) {
            if let Some(port) = module.find_port(port_name) {
                // A child's parameters are out of scope in the parent and FSM.
                // Preserve literal ranges and opaque HLS expressions verbatim.
                return match port.bit_width_with_parameters(&module.parameters) {
                    Some(width) if port.bit_width().is_none() => Width::bits(width),
                    _ => port.width.clone(),
                };
            }
        }
        declaration
            .filter(|port| port.cat.is_scalar())
            .and_then(|port| Width::bits(port.width))
    }
}

/// A floorplanned async bridge shares its child's routed reset.
fn instance_reset_exprs(distributed_control: bool, logical_inst_name: &str) -> (Expr, Expr) {
    if distributed_control {
        let reset_n = Expr::ident(
            distributed_control::DistributedControlPlan::child_reset_name(logical_inst_name),
        );
        (reset_n.clone(), Expr::logical_not(reset_n))
    } else {
        (Expr::ident(HANDSHAKE_RST_N), Expr::ident(HANDSHAKE_RST))
    }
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
