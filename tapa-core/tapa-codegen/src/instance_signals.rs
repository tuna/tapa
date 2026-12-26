//! Handshake and control signals for task instances.

use std::collections::BTreeMap;

use tapa_ir::{Arg, TaskInstance};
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
    instance_name: String,
    wire_base: String,
    pub is_autorun: bool,
    pub(crate) args: &'a BTreeMap<String, Arg>,
}

impl<'a> InstanceSignals<'a> {
    /// A negative invocation step selects a detached child.
    pub fn for_invocation(logical_name: &str, invocation: &'a TaskInstance, prefix: &str) -> Self {
        let instance_name = tapa_ir::port::sanitize_identifier_name(logical_name);
        assert!(!instance_name.is_empty(), "instance name must not be empty");
        let wire_base = if prefix.is_empty() {
            format!("{instance_name}__")
        } else {
            // Escaped bases must be prefix-free even for overlapping names.
            format!("{prefix}{}_{instance_name}__", instance_name.len())
        };
        Self {
            instance_name,
            wire_base,
            is_autorun: invocation.step < 0,
            args: &invocation.args,
        }
    }

    /// Scalar pins keep their declared spelling. Check each generated
    /// suffix against the invocation itself, including any added underscores.
    pub fn private_name(&self, mut name: String) -> String {
        while name
            .strip_prefix(&self.wire_base)
            .and_then(|key| self.args.get(key))
            .is_some_and(|arg| arg.cat.is_scalar())
        {
            name.push('_');
        }
        name
    }

    /// The sanitized hierarchy name used by floorplans and constraints.
    pub fn instance_name(&self) -> &str {
        &self.instance_name
    }

    /// A scalar such as `data_offset` owns its name even when the child
    /// also has a memory interface named `data`.
    pub fn offset(&self, interface: &str) -> String {
        self.private_name(format!("{}{interface}_offset", self.wire_base))
    }

    pub fn scalar_name(&self, port: &str) -> String {
        format!("{}{port}", self.wire_base)
    }

    pub fn name(&self, pin: &str) -> String {
        self.private_name(self.scalar_name(pin))
    }

    pub fn expr(&self, pin: &str) -> Expr {
        Expr::ident(self.name(pin))
    }

    /// Only a joined invocation reports completion to its parent.
    pub fn completion(&self) -> Option<String> {
        (!self.is_autorun).then(|| self.name("is_done"))
    }

    pub fn handshake(&self) -> &'static [&'static str] {
        if self.is_autorun {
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

    impl InstanceSignals<'static> {
        pub fn new(logical_name: &str, is_autorun: bool) -> Self {
            static EMPTY: TaskInstance = TaskInstance {
                name: None,
                args: BTreeMap::new(),
                step: 0,
                position: 0,
            };
            Self {
                is_autorun,
                ..Self::for_invocation(logical_name, &EMPTY, "")
            }
        }
    }

    #[test]
    fn controller_and_child_agree_on_the_handshake() {
        for (autorun, pins) in [(false, 4), (true, 2)] {
            let sig = InstanceSignals::new("child_0", autorun);
            let mut wires: Vec<_> = sig
                .instance_portargs()
                .map(|p| p.connection.to_string())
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
