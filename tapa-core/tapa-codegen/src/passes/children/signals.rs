//! Child instance connections and local control wiring.

use std::collections::{BTreeMap, HashMap};

use tapa_protocol::{HANDSHAKE_RST, HANDSHAKE_RST_N, HANDSHAKE_START};
use tapa_rtl::builder::{Expr, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

use super::instance::{child_memory_lanes, ChildInstance, StreamSource};
use crate::error::CodegenError;
use crate::instance_signals::InstanceSignals;
use crate::passes::fifos::fifo_base;
use crate::passes::{
    add_wire, controllers, passthrough, register, AxiPipeline, ControlSource, LocalControl,
    TaskControl,
};
use crate::rtl_state::MMapConnection;
use crate::state::{Interfaces, ModulePorts};

/// Wire the child instances and finish the local FSM when present.
pub fn connect(
    interfaces: &Interfaces<'_>,
    task_name: &str,
    connections: &BTreeMap<String, MMapConnection>,
    mut parent: Option<&mut Declarations<'_>>,
    mut control: TaskControl<'_>,
    pipelines: &[AxiPipeline<'_>],
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(), CodegenError> {
    let graph = interfaces.graph;
    let task = &graph.tasks[task_name];
    let ports = interfaces.get(task_name);
    let source = ControlSource::Parent(ports);
    let pipelines: HashMap<_, _> = pipelines.iter().map(AxiPipeline::child_wire).collect();
    let mut positions = HashMap::new();
    for (child_name, idx, instance) in task.invocations() {
        let name = instance.canonical_name(child_name, idx);
        let local;
        let bind = |sig| ChildInstance {
            child_name,
            ports: interfaces.get(child_name),
            sig,
            args: &instance.args,
        };
        let (inst, routed_reset) = match &mut control {
            TaskControl::Distributed(plan) => {
                let (signals, reset_n) = plan.instantiate_child(parent.as_deref_mut(), &name)?;
                (bind(signals), reset_n)
            }
            TaskControl::Local(controller) => {
                local = InstanceSignals::for_invocation(&name, instance, controller.wire_prefix);
                let inst = bind(&local);
                controller.wire_child(parent.as_deref_mut(), &inst, source, interfaces)?;
                (inst, None)
            }
        };
        if let Some((parent, ports)) = parent.as_deref_mut().zip(ports) {
            let source = |name: &str| {
                if let Some(fifo) = task
                    .fifos
                    .get(name)
                    .filter(|f| interfaces.owns_fifo(task_name, f))
                {
                    StreamSource::Fifo(fifo_base(ports, name, fifo))
                } else if task_name == graph.top {
                    StreamSource::Kernel(ports)
                } else {
                    StreamSource::Forwarded(ports)
                }
            };
            let child = inst.build(
                parent,
                |port, wire| {
                    let conn = &connections[wire];
                    let next = positions.entry(conn.arg_name.as_str()).or_default();
                    let direct = pipelines.get(wire).copied();
                    child_memory_lanes(conn, direct, next, (&name, port))
                },
                source,
                |port| views(child_name, port).is_some(),
                instance_reset_exprs(routed_reset),
            )?;
            parent.add_instance(child);
        }
    }

    if let TaskControl::Local(mut local) = control {
        // Output rings hold done until their frames are in memory. A
        // distributed plan gates its own root controller on these wires.
        for drained in crate::passes::rings::drained_signals(local.rings) {
            local.completions.push(drained.clone());
            local.forward(Port::new(drained, Direction::Input, None))?;
        }
        controllers::add_global(&mut local.fsm, &local.completions)?;
        if let Some(parent) = parent {
            parent.add_instance(local.instance);
        }
    }
    Ok(())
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
        source: ControlSource<'_, '_>,
        interfaces: &Interfaces<'_>,
    ) -> Result<(), CodegenError> {
        let sig = inst.sig;
        for port in sig.fsm_ports() {
            if let Some(parent) = parent.as_deref_mut() {
                add_wire(parent, &port.name, 1)?;
            }
            self.forward(port)?;
        }
        // A detached task must see exactly the launch accepted in IDLE.
        // Joined children already gate the parent's return to IDLE.
        let (start, completion) = if sig.is_autorun {
            (controllers::START_Q, Expr::lit(""))
        } else {
            let done = sig.is_done_name();
            if let Some(parent) = parent.as_deref_mut() {
                add_wire(parent, &done, 1)?;
            }
            self.completions.push(done.clone());
            self.forward(Port::new(&done, Direction::Output, None))?;
            (HANDSHAKE_START, Expr::ident(done))
        };
        let mut controller = sig.controller(
            sig.name("state"),
            HANDSHAKE_RST_N,
            Expr::ident(start),
            Expr::ident(controllers::DONE_Q),
            completion,
        );
        controller.params.push(ParamArg::int("DISTRIBUTED", false));
        self.fsm.add_instance(controller);
        // Register each control value for one cycle in the FSM module.
        for (port, arg) in inst.args {
            let declaration = interfaces.declarations.port(inst.child_name, port);
            source.drive(declaration, inst.sig, port, arg, |output, driver| {
                let width = if arg.cat.is_scalar() {
                    Self::resolve_child_scalar_width(inst.ports, port, declaration)
                } else {
                    Width::bits(tapa_protocol::AXI_ADDR_WIDTH)
                };
                if let Some(module) = parent.as_deref_mut() {
                    module.add_signal(Signal::new(&output, Wire, width.clone()))?;
                }
                self.add_pipeline_stage(sig, output, driver, width)
            })?;
        }
        Ok(())
    }

    /// The parent and all three FSM declarations use the same range.
    fn add_pipeline_stage(
        &mut self,
        signals: &InstanceSignals,
        output: String,
        driver: Expr,
        width: Option<Width>,
    ) -> Result<(), CodegenError> {
        let input = signals.private_name(format!("{output}_in"));
        let storage = signals.private_name(format!("{output}_reg"));
        self.fsm
            .add_port(Port::new(&input, Direction::Input, width.clone()))?;
        self.instance.ports.push(PortArg::new(&input, driver));
        self.forward(Port::new(&output, Direction::Output, width.clone()))?;
        self.fsm.add_signal(Signal::new(&storage, Reg, width))?;
        self.fsm.add_always(register(&storage, Expr::ident(input)));
        self.fsm.drive(output, Expr::ident(storage));
        Ok(())
    }

    /// Resolve the scalar port width from the child module header or the design.
    fn resolve_child_scalar_width(
        ports: Option<&ModulePorts<'_>>,
        port_name: &str,
        declaration: Option<&tapa_ir::Port>,
    ) -> Option<Width> {
        let declared = declaration
            .filter(|p| p.cat.is_scalar() && p.width > 0)
            .map(|p| p.width);
        let Some((pin, actual)) = ports.and_then(|p| p.scalar(port_name)) else {
            return declared.and_then(Width::bits);
        };
        // A named constant or function belongs to the child. Use the
        // graph's scalar width if the pin's expression is opaque.
        match actual.or(declared) {
            Some(bits) if pin.width.as_ref().is_some_and(references_name) => Width::bits(bits),
            _ => pin.width.clone(),
        }
    }
}

// Keep independent expressions such as 8*4-1 intact. Escaped names
// can look like numbers, and quoted literals can contain letters.
fn references_name(width: &Width) -> bool {
    width
        .msb
        .iter()
        .chain(&width.lsb)
        .flat_map(|token| tapa_protocol::verilog::words(token))
        .any(|(word, _)| {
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
