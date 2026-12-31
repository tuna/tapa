//! Child instance connections and local control wiring.

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};

use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::module::identifier;
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

use super::instance::ChildInstance;
use crate::error::CodegenError;
use crate::instance_signals::InstanceSignals;
use crate::passes::{
    add_wire,
    controllers::{GlobalController, DONE_Q},
    passthrough, AxiPipeline, ControlSource, LocalControl, TaskControl, WireNames,
};
use crate::rtl_state::Connections;
use crate::state::Interfaces;

/// Wire the child instances and finish the local FSM when present.
pub fn connect(
    interfaces: &Interfaces<'_>,
    (task_name, wires): (&str, &WireNames),
    connections: &Connections<'_>,
    mut parent: Option<&mut Declarations<'_>>,
    mut control: TaskControl<'_, '_>,
    pipelines: &[AxiPipeline<'_>],
) -> Result<(), CodegenError> {
    let ports = interfaces.get(task_name);
    let pipelines: HashMap<_, _> = pipelines.iter().map(AxiPipeline::child_wire).collect();
    let is_local = matches!(control, TaskControl::Local(_));
    for (ordinal, (call, name)) in wires.children.iter().enumerate() {
        let (child_name, i, instance) = *call;
        let local;
        let bind = |sig| ChildInstance {
            call: *call,
            parent: ports,
            ports: interfaces.get(child_name),
            sig,
            wires,
            connections,
            pipelines: &pipelines,
        };
        let (inst, routed_reset) = match &mut control {
            TaskControl::Distributed(plan) => {
                let (signals, reset_n) = plan.instantiate_child(parent.as_deref_mut(), name)?;
                (bind(signals), reset_n)
            }
            TaskControl::Local(controller) => {
                local = InstanceSignals::for_invocation(name, instance, (&wires.prefix, ordinal));
                let inst = bind(&local);
                controller.wire_child(parent.as_deref_mut(), &inst, interfaces)?;
                (inst, None)
            }
        };
        if let Some(parent) = parent.as_deref_mut() {
            let child = inst.build(parent, instance_reset_exprs(routed_reset))?;
            if is_local {
                if let Some(port) = inst.open_scalar(&child.ports) {
                    return Err(tapa_ir::ParseError::Schema {
                        path: format!("tasks.{task_name}.tasks.{child_name}[{i}].args.{port}"),
                        message: format!(
                            "scalar input `{child_name}.{port}` requires a scalar argument"
                        ),
                    }
                    .into());
                }
            }
            parent.add_instance(child);
        }
    }

    if let TaskControl::Local(mut local) = control {
        // Only the local FSM needs extra ports for output ring completion.
        for drained in crate::passes::rings::drained_signals(&wires.rings) {
            local.forward(Port::new(drained, Direction::Input, None))?;
        }
        GlobalController::Local.instantiate(local.fsm, &local.completions, &wires.rings)?;
        if let Some(parent) = parent {
            parent.add_instance(local.instance);
        }
    }
    Ok(())
}

impl ChildInstance<'_, '_> {
    /// A partial header may omit a scalar or reuse its name on a handshake
    /// or stream. Look for actual inputs left open by the named connections.
    fn open_scalar(&self, ports: &[PortArg]) -> Option<&str> {
        let pins = self.ports?;
        let wired = LazyCell::new(|| {
            ports
                .iter()
                .map(|arg| identifier(&arg.name))
                .collect::<HashSet<_>>()
        });
        crate::passes::unbound_scalars(pins.task, self.call.2).find(|name| {
            pins.scalar(name).is_some_and(|(pin, _)| {
                pin.direction == Direction::Input && !wired.contains(identifier(&pin.name))
            })
        })
    }
}

impl LocalControl<'_> {
    /// The FSM interface and its parent connection use the same identifier.
    fn forward(&mut self, port: Port) -> Result<(), tapa_rtl::BuilderError> {
        self.instance.ports.push(passthrough(&port.name));
        self.fsm.add_port(port)
    }

    /// The local FSM owns the child handshake and the scalar/offset stages.
    fn wire_child(
        &mut self,
        mut parent: Option<&mut Declarations<'_>>,
        inst: &ChildInstance<'_, '_>,
        interfaces: &Interfaces<'_>,
    ) -> Result<(), CodegenError> {
        let sig = inst.sig;
        let completion = sig.completion();
        let done = completion
            .as_ref()
            .map(|pin| Port::new(pin, Direction::Output, None));
        for port in sig.fsm_ports().chain(done) {
            if let Some(parent) = parent.as_deref_mut() {
                add_wire(parent, &port.name, 1)?;
            }
            self.forward(port)?;
        }
        let join = completion.as_deref().map(|done| (DONE_Q, done));
        self.fsm.add_instance(sig.controller(None, join));
        self.completions.extend(completion);
        // The output port carries the same range as its parent wire.
        // An unbounded reg marks that port as the one-cycle storage.
        let source = ControlSource::Parent(inst.parent, inst.wires);
        source.drive(interfaces, inst.call.0, sig, |output, driver, width| {
            let width = width.local();
            if let Some(module) = parent.as_deref_mut() {
                module.add_signal(Signal::new(&output, Wire, width.clone()))?;
            }
            let input = [output.as_str(), "_in"].concat();
            self.fsm
                .add_port(Port::new(&input, Direction::Input, width.clone()))?;
            self.instance.ports.push(PortArg::new(&input, driver));
            self.forward(Port::new(&output, Direction::Output, width))?;
            self.fsm.add_signal(Signal::new(&output, Reg, None))?;
            self.fsm
                .register(HANDSHAKE_CLK, &output, Expr::ident(input));
            Ok(())
        })
    }
}

impl crate::passes::ControlWidth<'_> {
    fn local(self) -> Option<Width> {
        let Some((pin, actual)) = self.pin else {
            return self.declared.and_then(Width::bits);
        };
        // A named constant or function belongs to the child. Use the
        // graph's scalar width if the pin's expression is opaque.
        match actual.or(self.declared) {
            Some(bits) if pin.width.as_ref().is_some_and(references_name) => Width::bits(bits),
            _ => pin.width.clone(),
        }
    }
}

// Keep independent expressions such as 8*4-1 intact. Escaped names
// can look like numbers, and quoted literals can contain letters.
fn references_name(width: &Width) -> bool {
    tapa_protocol::verilog::words(width.as_str()).any(|(word, _)| {
        word.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '\\'))
    })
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
