//! Clocked state transitions shared by the global and joined child controllers.

use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{AlwaysBlock, CaseItem, ContinuousAssign, Expr, Statement};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::Width;
use tapa_rtl::signal::Signal;
use tapa_rtl::signal::SignalKind::{Reg, Wire};

/// Start a task's FSM module with its external handshake.
pub fn create_fsm_module<'a>(
    fsms: &'a mut crate::state::ModuleTable,
    task_name: &str,
) -> Result<&'a mut MutableModule, crate::error::CodegenError> {
    let fsm_name = format!("{task_name}_fsm");
    let source = format!(
        "\
module {fsm_name} (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle
);
endmodule //{fsm_name}"
    );
    let module = MutableModule::from_parsed(tapa_rtl::VerilogModule::parse(&source)?);
    Ok(fsms
        .entry(task_name.to_owned())
        .insert_entry(module)
        .into_mut())
}

/// The encodings are shared for waveform readability. Controllers interact
/// through handshake wires. Only a child can wait for done after ready.
#[derive(Clone, Copy)]
pub enum State {
    Idle,
    Running,
    Done,
    Waiting,
}

impl From<State> for Expr {
    fn from(value: State) -> Self {
        Self::lit(match value {
            State::Idle => "2'b00",
            State::Running => "2'b01",
            State::Done => "2'b10",
            State::Waiting => "2'b11",
        })
    }
}

pub struct StateRegister(Expr);

impl StateRegister {
    pub fn new(name: impl Into<String>) -> Self {
        Self(Expr::ident(name))
    }

    pub fn is(&self, value: State) -> Expr {
        Expr::eq(self.0.clone(), value.into())
    }

    pub fn set(&self, value: State) -> Statement {
        Statement::NonblockingAssign {
            lhs: self.0.clone(),
            rhs: value.into(),
        }
    }

    /// The first true guard wins. Hold the state if none match.
    pub fn transitions<const N: usize>(&self, from: State, guards: [(Expr, State); N]) -> CaseItem {
        let mut body = Vec::new();
        for (cond, next) in guards.into_iter().rev() {
            body = vec![Statement::If {
                cond,
                then_body: vec![self.set(next)],
                else_body: body,
            }];
        }
        CaseItem::new(from.into(), body)
    }

    pub fn clock(&self, items: Vec<CaseItem>, default: Option<State>) -> AlwaysBlock {
        AlwaysBlock::posedge(
            HANDSHAKE_CLK,
            vec![Statement::If {
                cond: Expr::ident(HANDSHAKE_RST),
                then_body: vec![self.set(State::Idle)],
                else_body: vec![Statement::Case {
                    expr: self.0.clone(),
                    items,
                    default: default.map(|state| self.set(state)).into_iter().collect(),
                }],
            }],
        )
    }
}

/// Wire names for the start and done handshake nets.
pub const START_Q: &str = "__tapa_start_q";
pub const DONE_Q: &str = "__tapa_done_q";

/// The global program FSM's state register.
const STATE: &str = "__tapa_state";

/// High for the one cycle the global FSM accepts a start (`start_q` while
/// IDLE): one invocation of the task. Each starts every detached child once.
pub fn launch() -> Expr {
    Expr::logical_and(
        Expr::ident(START_Q),
        StateRegister::new(STATE).is(State::Idle),
    )
}

/// The global controller accepts a start in IDLE. Every joined child
/// holds its completion until the controller enters DONE for a cycle.
pub fn apply_global_fsm(
    module: &mut MutableModule,
    completions: &[String],
) -> Result<(), tapa_rtl::BuilderError> {
    use State::{Done, Idle, Running};

    module.add_signal(Signal::new(STATE, Reg, Width::bits(2)))?;
    for name in [HANDSHAKE_RST, START_Q, DONE_Q] {
        module.add_signal(Signal::new(name, Wire, None))?;
    }

    let state = StateRegister::new(STATE);
    let all_done = Expr::all(completions.iter().map(Expr::ident));
    module.add_always(state.clock(
        vec![
            state.transitions(Idle, [(Expr::ident(HANDSHAKE_START), Running)]),
            state.transitions(Running, [(all_done, Done)]),
            CaseItem::new(Done.into(), vec![state.set(Idle)]),
        ],
        None,
    ));

    for (name, value) in [
        (
            HANDSHAKE_RST,
            Expr::logical_not(Expr::ident(HANDSHAKE_RST_N)),
        ),
        (START_Q, Expr::ident(HANDSHAKE_START)),
        (HANDSHAKE_IDLE, state.is(Idle)),
        (DONE_Q, state.is(Done)),
        (HANDSHAKE_DONE, Expr::ident(DONE_Q)),
        (HANDSHAKE_READY, Expr::ident(DONE_Q)),
    ] {
        module.add_assign(ContinuousAssign::new(Expr::ident(name), value));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapa_rtl::VerilogModule;

    #[test]
    fn apply_global_fsm_to_module() {
        let source = "module top_fsm (\n  input wire ap_clk,\n  input wire ap_rst_n,\n  input wire ap_start,\n  output wire ap_done,\n  output wire ap_ready,\n  output wire ap_idle\n);\nendmodule";
        let module = VerilogModule::parse(source).unwrap();
        let mut mm = MutableModule::from_parsed(module);
        apply_global_fsm(
            &mut mm,
            &["child_a__is_done".into(), "child_b__is_done".into()],
        )
        .unwrap();
        let emitted = mm.emit().unwrap();
        assert!(emitted.contains("__tapa_state"), "got:\n{emitted}");
        // All three FSM state encodings appear.
        assert!(emitted.contains("2'b00"), "got:\n{emitted}");
        assert!(emitted.contains("2'b01"), "got:\n{emitted}");
        assert!(emitted.contains("2'b10"), "got:\n{emitted}");
        // RUNNING -> DONE gates on every child is_done.
        assert!(emitted.contains("child_a__is_done"), "got:\n{emitted}");
        assert!(emitted.contains("child_b__is_done"), "got:\n{emitted}");
        // ap_idle = (state == STATE_IDLE)
        assert!(emitted.contains("ap_idle"), "got:\n{emitted}");
        assert!(
            emitted.contains("always @(posedge ap_clk)"),
            "got:\n{emitted}"
        );
        // Start/done wires
        assert!(
            emitted.contains(START_Q),
            "should have start_q wire, got:\n{emitted}"
        );
        assert!(
            emitted.contains(DONE_Q),
            "should have done_q wire, got:\n{emitted}"
        );
        // ap_done driven from done_q, NOT directly from state
        assert!(
            emitted.contains(&format!("assign {HANDSHAKE_DONE} = {DONE_Q}")),
            "ap_done should be driven from done_q, got:\n{emitted}"
        );

        // With no children, RUNNING -> DONE is unconditional.
        let module = VerilogModule::parse(source).unwrap();
        let mut mm = MutableModule::from_parsed(module);
        apply_global_fsm(&mut mm, &[]).unwrap();
        let emitted = mm.emit().unwrap();
        assert!(
            emitted.contains("1'b1"),
            "should have unconditional done, got:\n{emitted}"
        );
    }
}
