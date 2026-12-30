//! Handshake and control signals for task instances.

use std::borrow::Cow;

use tapa_ir::TaskInstance;
use tapa_protocol::{HANDSHAKE, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_START};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::port::{Direction, Port};

/// Controller interfaces declare ready before idle.
pub const CONTROLLER_HANDSHAKE: [&str; 4] = {
    let [start, done, idle, ready] = HANDSHAKE;
    [start, done, ready, idle]
};

/// Handshake signals for a single task instance.
#[derive(Debug)]
pub struct InstanceSignals<'a> {
    instance_name: Cow<'a, str>,
    wire_base: String,
    pub invocation: &'a TaskInstance,
}

impl<'a> InstanceSignals<'a> {
    pub fn for_invocation(
        logical_name: &'a str,
        invocation: &'a TaskInstance,
        (prefix, ordinal): (&str, usize),
    ) -> Self {
        let instance_name = tapa_ir::port::rtl_identifier(logical_name);
        assert!(!instance_name.is_empty(), "instance name must not be empty");
        // Ordinals separate instances. The final suffix distinguishes
        // handshake signals, scalar values, addresses and FSM stages.
        let wire_base = [prefix, "i", &ordinal.to_string(), "_"].concat();
        Self {
            instance_name,
            wire_base,
            invocation,
        }
    }

    /// The sanitized hierarchy name used by floorplans and constraints.
    pub fn instance_name(&self) -> &str {
        &self.instance_name
    }

    pub fn offset(&self, interface: &str) -> String {
        [self.wire_base.as_str(), interface, "_offset"].concat()
    }

    pub fn scalar_name(&self, port: &str) -> String {
        // Keep the logical argument distinct from a literal p_0.
        let escape = if port.contains('[') { "\\" } else { "" };
        [escape, &self.wire_base, port, "_arg"].concat()
    }

    pub fn name(&self, pin: &str) -> String {
        [self.wire_base.as_str(), pin].concat()
    }

    pub fn expr(&self, pin: &str) -> Expr {
        Expr::ident(self.name(pin))
    }

    /// Only a joined invocation reports completion to its parent.
    pub fn completion(&self) -> Option<String> {
        (!self.invocation.is_autorun()).then(|| self.name("is_done"))
    }

    pub fn handshake(&self) -> &'static [&'static str] {
        if self.invocation.is_autorun() {
            &[HANDSHAKE_START, HANDSHAKE_READY]
        } else {
            &HANDSHAKE
        }
    }

    pub fn instance_portargs(&self) -> impl Iterator<Item = PortArg> + '_ {
        self.handshake()
            .iter()
            .map(|&pin| PortArg::new(pin, self.expr(pin)))
    }

    /// The FSM lists the start and ready pair before completion inputs.
    pub fn fsm_ports(&self) -> impl Iterator<Item = Port> + '_ {
        use Direction::{Input, Output};
        [
            (HANDSHAKE_START, Output),
            (HANDSHAKE_READY, Input),
            (HANDSHAKE_DONE, Input),
            (HANDSHAKE_IDLE, Input),
        ]
        .into_iter()
        .filter(|(pin, _)| self.handshake().contains(pin))
        .map(|(pin, direction)| Port::new(self.name(pin), direction, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl<'a> InstanceSignals<'a> {
        pub fn new(logical_name: &'a str, is_autorun: bool) -> Self {
            const fn call(step: i64) -> TaskInstance {
                TaskInstance {
                    name: None,
                    args: std::collections::BTreeMap::new(),
                    step,
                    position: 0,
                }
            }
            static CALLS: [TaskInstance; 2] = [call(0), call(-1)];
            Self::for_invocation(
                logical_name,
                &CALLS[usize::from(is_autorun)],
                ("__tapa_", 0),
            )
        }
    }

    #[test]
    fn controller_and_child_agree_on_the_handshake() {
        for (autorun, pins) in [(false, 4), (true, 2)] {
            let sig = InstanceSignals::new("child_0", autorun);
            let mut wires: Vec<_> = sig
                .instance_portargs()
                .map(|p| p.value.to_string())
                .collect();
            let mut ports: Vec<_> = sig.fsm_ports().map(|p| p.name).collect();
            assert_eq!(wires.len(), pins);
            wires.sort();
            ports.sort();
            assert_eq!(wires, ports);
        }
    }

    #[test]
    #[should_panic(expected = "instance name must not be empty")]
    fn empty_name_rejected() {
        let _sig = InstanceSignals::new("", false);
    }
}
