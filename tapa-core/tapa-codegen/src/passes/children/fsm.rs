//! Per-instance child FSM blocks and their start/done assigns.

use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_READY, HANDSHAKE_RST, HANDSHAKE_START,
};
use tapa_rtl::builder::{AlwaysBlock, ContinuousAssign, Expr, Statement};

use crate::instance_signals::InstanceSignals;
use crate::program::State::{Done, Idle, Running, Waiting};

/// A joined child can finish when it accepts a start, or later. Hold DONE
/// until the global controller releases every joined child together.
pub fn generate_child_fsm(
    sig: &InstanceSignals,
    start_input: Expr,
    done_release: Expr,
) -> AlwaysBlock {
    let state = sig.state();
    let done = sig.expr(HANDSHAKE_DONE);
    let ready = sig.expr(HANDSHAKE_READY);
    let finished = Expr::logical_and(ready.clone(), done.clone());
    state.clock(
        vec![
            state.transitions(Idle, [(start_input, Running)]),
            state.transitions(Running, [(finished, Done), (ready, Waiting)]),
            state.transitions(Waiting, [(done, Done)]),
            state.transitions(Done, [(done_release, Idle)]),
        ],
        Some(Idle),
    )
}

pub fn generate_is_done_assign(sig: &InstanceSignals) -> ContinuousAssign {
    ContinuousAssign::new(Expr::ident(sig.is_done_name()), sig.state().is(Done))
}

/// Generate the start logic for an autorun (detached) child instance.
///
/// A detached child starts once per parent invocation: `launch` is high for
/// the one cycle the parent accepts its start, which raises the child's
/// start and holds it until the child takes it with `ap_ready`. A launch
/// that arrives while the start is still held is queued in
/// `{instance}__ap_start_pending` and raises the start again right after
/// that handshake, so a finite child still running from the last
/// invocation runs once more rather than missing this one. One launch
/// queues at most: a further launch before the handshake merges with it. A
/// child that never returns never takes its start, which then stays high
/// until reset.
pub fn generate_autorun_start(sig: &InstanceSignals, launch: Expr) -> AlwaysBlock {
    let start = sig.expr(HANDSHAKE_START);
    let pending = Expr::ident(sig.start_pending_name());
    let assign = |lhs: &Expr, rhs: Expr| Statement::NonblockingAssign {
        lhs: lhs.clone(),
        rhs,
    };
    AlwaysBlock::posedge(
        HANDSHAKE_CLK,
        vec![Statement::If {
            cond: Expr::ident(HANDSHAKE_RST),
            then_body: vec![
                assign(&start, Expr::lit("1'b0")),
                assign(&pending, Expr::lit("1'b0")),
            ],
            else_body: vec![Statement::If {
                // The child takes the held start: a launch in the same cycle
                // keeps it held, else a queued launch does.
                cond: Expr::logical_and(start.clone(), sig.expr(HANDSHAKE_READY)),
                then_body: vec![Statement::If {
                    cond: launch.clone(),
                    then_body: vec![assign(&start, Expr::lit("1'b1"))],
                    else_body: vec![
                        assign(&start, pending.clone()),
                        assign(&pending, Expr::lit("1'b0")),
                    ],
                }],
                else_body: vec![Statement::If {
                    cond: launch,
                    then_body: vec![
                        assign(&start, Expr::lit("1'b1")),
                        assign(&pending, start.clone()),
                    ],
                    else_body: vec![],
                }],
            }],
        }],
    )
}

pub fn generate_start_assign(sig: &InstanceSignals) -> ContinuousAssign {
    ContinuousAssign::new(sig.expr(HANDSHAKE_START), sig.state().is(Running))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_fsm_has_four_states_with_done_hold() {
        let sig = InstanceSignals::new("child_0", false);
        let start_input = Expr::ident("global_start_q");
        let done_release = Expr::ident("global_done_q");
        let block = generate_child_fsm(&sig, start_input, done_release);
        let text = block.to_string();
        assert!(text.contains("case (child_0__state)"), "got:\n{text}");
        assert!(text.contains("2'b00"), "got:\n{text}");
        assert!(text.contains("2'b01"), "got:\n{text}");
        assert!(text.contains("2'b10"), "got:\n{text}");
        assert!(text.contains("2'b11"), "got:\n{text}");
        // IDLE->RUNNING uses global_start_q
        assert!(
            text.contains("global_start_q"),
            "should use start input, got:\n{text}"
        );
        // DONE->IDLE gated by global_done_q (not unconditional)
        assert!(
            text.contains("global_done_q"),
            "DONE->IDLE should be gated by done_release, got:\n{text}"
        );
    }

    #[test]
    fn autorun_start_is_held_until_ready_and_queues_one_launch() {
        let sig = InstanceSignals::new("auto_inst", true);
        let block = generate_autorun_start(&sig, Expr::ident("launch"));
        let text = block.to_string();
        for needle in [
            "auto_inst__ap_start <= 1'b0",
            "auto_inst__ap_start_pending <= 1'b0",
            "if ((auto_inst__ap_start && auto_inst__ap_ready))",
            "if (launch)",
            "auto_inst__ap_start <= 1'b1",
            "auto_inst__ap_start <= auto_inst__ap_start_pending",
            "auto_inst__ap_start_pending <= auto_inst__ap_start",
        ] {
            assert!(text.contains(needle), "missing `{needle}`:\n{text}");
        }
        assert!(
            !text.contains("if (ap_start)"),
            "a detached start follows the parent's launch, not its held start:\n{text}"
        );
    }

    #[test]
    fn start_assign_checks_running_state() {
        let sig = InstanceSignals::new("child_0", false);
        let assign = generate_start_assign(&sig);
        let text = assign.to_string();
        assert!(
            text.contains("child_0__ap_start") && text.contains("2'b01"),
            "got: {text}"
        );
    }
}
