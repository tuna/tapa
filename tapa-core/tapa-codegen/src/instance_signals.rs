//! Handshake and control signals for task instances.

use std::collections::BTreeSet;

use tapa_ir::TaskInstance;
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

use crate::program::StateRegister;

/// HLS task control pins in child connection order.
pub const HANDSHAKE: [&str; 4] = [
    HANDSHAKE_START,
    HANDSHAKE_DONE,
    HANDSHAKE_IDLE,
    HANDSHAKE_READY,
];

/// Controller interfaces declare ready before idle.
pub const CONTROLLER_HANDSHAKE: [&str; 4] = {
    let [start, done, idle, ready] = HANDSHAKE;
    [start, done, ready, idle]
};

pub fn task_handshake() -> impl Iterator<Item = &'static str> {
    [HANDSHAKE_CLK, HANDSHAKE_RST_N]
        .into_iter()
        .chain(HANDSHAKE)
}

/// Handshake signals for a single task instance.
#[derive(Debug)]
pub struct InstanceSignals {
    instance_name: String,
    wire_base: String,
    pub is_autorun: bool,
    scalars: BTreeSet<String>,
}

impl InstanceSignals {
    /// A negative invocation step selects a detached child.
    pub fn new(logical_name: &str, is_autorun: bool) -> Self {
        let instance_name = tapa_ir::port::sanitize_identifier_name(logical_name);
        assert!(!instance_name.is_empty(), "instance name must not be empty");
        Self {
            wire_base: instance_name.clone(),
            instance_name,
            is_autorun,
            scalars: BTreeSet::new(),
        }
    }

    pub fn for_invocation(logical_name: &str, invocation: &TaskInstance, prefix: &str) -> Self {
        let mut signals = Self::new(logical_name, invocation.step < 0);
        if !prefix.is_empty() {
            // Escaped bases must be prefix-free even for overlapping names.
            let name = signals.instance_name();
            signals.wire_base = format!("{prefix}{}_{name}", name.len());
        }
        signals.scalars = invocation
            .args
            .iter()
            .filter(|(_, arg)| arg.cat.is_scalar())
            .map(|(port, _)| signals.name(port))
            .collect();
        signals
    }

    /// A scalar can share a private wire's default name. Keep the scalar
    /// spelling, appending underscores to the generated suffix as needed.
    pub fn private_name(&self, mut name: String) -> String {
        while self.scalars.contains(&name) {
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
        self.private_name(format!("{}__{interface}_offset", self.wire_base))
    }

    pub fn name(&self, pin: &str) -> String {
        format!("{}__{pin}", self.wire_base)
    }

    pub fn expr(&self, pin: &str) -> Expr {
        Expr::ident(self.name(pin))
    }

    pub fn is_done_name(&self) -> String {
        self.private_name(self.name("is_done"))
    }

    pub fn start_pending_name(&self) -> String {
        self.private_name(format!("{}__{HANDSHAKE_START}_pending", self.wire_base))
    }

    fn state_name(&self) -> String {
        self.private_name(self.name("state"))
    }

    pub fn state(&self) -> StateRegister {
        StateRegister::new(self.state_name())
    }

    /// Register declarations live in the local FSM.
    pub fn all_signals(&self) -> Vec<Signal> {
        if self.is_autorun {
            vec![
                Signal::new(self.name(HANDSHAKE_START), Reg, None),
                Signal::new(self.start_pending_name(), Reg, None),
                Signal::new(self.name(HANDSHAKE_READY), Wire, None),
            ]
        } else {
            vec![
                Signal::new(self.state_name(), Reg, Width::bits(2)),
                Signal::new(self.name(HANDSHAKE_START), Wire, None),
                Signal::new(self.name(HANDSHAKE_DONE), Wire, None),
                Signal::new(self.is_done_name(), Wire, None),
                Signal::new(self.name(HANDSHAKE_IDLE), Wire, None),
                Signal::new(self.name(HANDSHAKE_READY), Wire, None),
            ]
        }
    }

    /// A detached child holds start until ready. Nothing waits for it to finish.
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
    use crate::program::State;

    #[test]
    fn non_autorun_signals() {
        let sig = InstanceSignals::new("child_0", false);
        let signals = sig.all_signals();
        assert_eq!(
            signals.len(),
            6,
            "should have state, start, done, is_done, idle, ready"
        );
        assert_eq!(signals[0].name, "child_0__state");
        assert_eq!(signals[1].name, "child_0__ap_start");
    }

    #[test]
    fn autorun_signals() {
        let sig = InstanceSignals::new("auto_inst", true);
        let signals = sig.all_signals();
        assert_eq!(
            signals.len(),
            3,
            "autorun should have start and pending regs and a ready wire"
        );
    }

    #[test]
    fn set_state_produces_nonblocking_assign() {
        let sig = InstanceSignals::new("inst", false);
        let stmt = sig.state().set(State::Running);
        let text = format!(
            "{}",
            tapa_rtl::builder::AlwaysBlock::posedge("clk", vec![stmt])
        );
        assert!(text.contains("inst__state <= 2'b01"), "got: {text}");
    }

    #[test]
    fn is_state_produces_equality() {
        let sig = InstanceSignals::new("inst", false);
        let expr = sig.state().is(State::Idle);
        assert_eq!(expr.to_string(), "(inst__state == 2'b00)");
    }

    #[test]
    fn instance_portargs_non_autorun() {
        let sig = InstanceSignals::new("child", false);
        let args = sig.instance_portargs();
        assert_eq!(args.count(), 4, "should have start, done, idle, ready");
    }

    #[test]
    fn instance_portargs_autorun() {
        let sig = InstanceSignals::new("child", true);
        let args = sig.instance_portargs();
        assert_eq!(args.count(), 2, "autorun should have start and ready");
    }

    #[test]
    #[should_panic(expected = "instance name must not be empty")]
    fn empty_name_rejected() {
        let _sig = InstanceSignals::new("", false);
    }

    #[test]
    fn fsm_ports_non_autorun() {
        let sig = InstanceSignals::new("child", false);
        let ports = sig.fsm_ports();
        assert_eq!(ports.count(), 4, "should have start, ready, done, idle");
    }

    #[test]
    fn fsm_ports_autorun() {
        let sig = InstanceSignals::new("child", true);
        let ports = sig.fsm_ports();
        assert_eq!(
            ports.count(),
            2,
            "autorun should have start and ready ports"
        );
    }
}
