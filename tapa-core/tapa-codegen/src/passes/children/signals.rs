//! Child instance connections and local control wiring.

use std::collections::BTreeMap;

use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::{AlwaysBlock, Expr, PortArg, Statement};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

use super::fsm::{
    generate_autorun_start, generate_child_fsm, generate_is_done_assign, generate_start_assign,
};
use super::instance::{child_mmaps, ChildInstance, StreamSource};
use crate::error::CodegenError;
use crate::instance_signals::{task_handshake, InstanceSignals};
use crate::passes::{passthrough, ControlSource, DirectAxiPipelinePlan, TaskControl};
use crate::program;
use crate::rtl_state::MMapConnection;
use crate::state::{Interfaces, ModulePorts};

/// Instantiate each child and return the completion signals for the controller.
pub fn connect(
    interfaces: &Interfaces<'_>,
    task_name: &str,
    connections: &BTreeMap<String, MMapConnection>,
    parent: Option<&mut MutableModule>,
    control: &mut TaskControl,
    pipelines: Option<&DirectAxiPipelinePlan>,
    rings: &[tapa_ir::Ring],
) -> Result<Vec<String>, CodegenError> {
    let graph = interfaces.state.data_design();
    let task = &graph.tasks[task_name];
    let ports = interfaces.get(task_name);
    let source = ControlSource::Parent(connections, ports);
    let mut wiring = Wiring {
        parent,
        fsm_portargs: task_handshake().map(passthrough).collect(),
    };
    let mut bindings = child_mmaps(connections, pipelines);
    let mut is_done = Vec::new();
    let mut views = graph.indexed_view_frames();
    for (child_name, idx, instance) in task.invocations() {
        let name = instance.canonical_name(child_name, idx);
        let local;
        let bind = |sig| ChildInstance {
            child_name,
            ports: interfaces.get(child_name),
            sig,
            args: &instance.args,
        };
        let (inst, routed_reset) = match control {
            TaskControl::Distributed(plan) => {
                let (signals, reset_n) =
                    plan.instantiate_child(wiring.parent.as_deref_mut(), &name)?;
                (bind(signals), reset_n)
            }
            TaskControl::Local { fsm, wire_prefix } => {
                local = InstanceSignals::for_invocation(&name, instance, wire_prefix);
                let inst = bind(&local);
                wiring.wire_local_child(fsm, &inst, source, &interfaces.declarations)?;
                (inst, None)
            }
        };
        if !inst.sig.is_autorun {
            is_done.push(inst.sig.is_done_name());
        }
        if let Some((parent, ports)) = wiring.parent.as_deref_mut().zip(ports) {
            let memory = bindings.remove(name.as_ref()).unwrap_or_default();
            let source = |name: &str| {
                if task.fifos.contains_key(name) {
                    StreamSource::Fifo
                } else if task_name == graph.top {
                    StreamSource::Kernel(ports)
                } else {
                    StreamSource::Forwarded(ports)
                }
            };
            let child = inst.build(
                parent,
                &memory,
                source,
                |port| views(child_name, port).is_some(),
                instance_reset_exprs(routed_reset),
            )?;
            parent.add_instance(child);
        }
    }

    if let TaskControl::Local { fsm, .. } = control {
        // Output rings hold done until their frames are in memory. A
        // distributed plan gates its own root controller on these wires.
        for drained in crate::passes::rings::drained_signals(rings) {
            is_done.push(drained.clone());
            wiring.forward(fsm, Port::new(drained, Direction::Input, None))?;
        }
        if let Some(parent) = wiring.parent.as_deref_mut() {
            parent.add_instance(
                tapa_rtl::builder::ModuleInstance::new(&fsm.inner.name, "__tapa_fsm_unit")
                    .with_ports(wiring.fsm_portargs),
            );
        }
    }
    Ok(is_done)
}

struct Wiring<'a> {
    parent: Option<&'a mut MutableModule>,
    fsm_portargs: Vec<PortArg>,
}

impl Wiring<'_> {
    /// The FSM interface and its parent connection use the same identifier.
    fn forward(
        &mut self,
        fsm: &mut MutableModule,
        port: Port,
    ) -> Result<(), tapa_rtl::BuilderError> {
        self.fsm_portargs.push(passthrough(&port.name));
        fsm.add_port(port)
    }

    /// The local FSM owns the child handshake and the scalar/offset stages.
    fn wire_local_child(
        &mut self,
        fsm: &mut MutableModule,
        inst: &ChildInstance<'_>,
        source: ControlSource<'_>,
        declarations: &tapa_ir::task::PortDeclarations<'_>,
    ) -> Result<(), CodegenError> {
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
        for (port, arg) in inst.args {
            let declaration = declarations.port(inst.child_name, port);
            for (output, driver) in source.signals(declaration, inst.sig, port, arg)? {
                let width = if arg.cat.is_scalar() {
                    Self::resolve_child_scalar_width(inst.ports, port, declaration)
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
    ) -> Result<(), CodegenError> {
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

    /// Resolve the scalar port width from the child module header or the design.
    fn resolve_child_scalar_width(
        ports: Option<&ModulePorts<'_>>,
        port_name: &str,
        declaration: Option<&tapa_ir::Port>,
    ) -> Option<Width> {
        if let Some(ports) = ports {
            if let Some(port) = ports.scalar(port_name) {
                // A child's parameters are out of scope in the parent and FSM.
                // Preserve literal ranges and opaque HLS expressions verbatim.
                return match port.bit_width_with_parameters(&ports.module.parameters) {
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
fn instance_reset_exprs(routed_reset: Option<String>) -> (Expr, Expr) {
    if let Some(name) = routed_reset {
        let reset_n = Expr::ident(name);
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
        let (reset_n, bridge_reset) = instance_reset_exprs(None);
        assert_eq!(reset_n.to_string(), HANDSHAKE_RST_N);
        // Active-high parent reset, not the negation of reset_n: the bridge
        // has no routed reset of its own in a non-floorplanned build.
        assert_eq!(bridge_reset.to_string(), HANDSHAKE_RST);
    }

    #[test]
    fn with_distributed_control_an_instance_uses_its_routed_reset() {
        let (reset_n, bridge_reset) = instance_reset_exprs(Some("worker_reset_n".to_owned()));
        assert_eq!(reset_n.to_string(), "worker_reset_n");
        // The bridge is co-located with its child, so it takes the child's
        // routed reset inverted -- never the parent's. Logical `!`, not
        // bitwise `~`: the reset is one bit and the bridge wants active-high.
        assert_eq!(bridge_reset.to_string(), format!("!{reset_n}"));
        assert_ne!(bridge_reset.to_string(), HANDSHAKE_RST);
    }
}
