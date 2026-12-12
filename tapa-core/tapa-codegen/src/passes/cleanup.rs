//! HLS-artifact cleanup: the first mutation stage each upper task runs.

use tapa_protocol::{
    HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST, HANDSHAKE_RST_N,
};
use tapa_rtl::builder::{ContinuousAssign, Expr};
use tapa_rtl::signal::SignalKind;

use super::distributed_control;

/// Clear the upper task's HLS body and normalize its handshake and reset.
pub(super) fn cleanup_hls_artifacts(mm: &mut tapa_rtl::mutation::MutableModule, distributed: bool) {
    // Upper tasks replace the complete HLS body. Only the parsed interface
    // needs cleanup, so release the body before applying the text filters.
    mm.body_text = String::new();
    mm.cleanup_hls_artifacts();
    mm.demote_output_port_regs_to_wires();
    for signal in &mut mm.inner.signals {
        if signal.kind == SignalKind::Reg
            && matches!(
                signal.name.as_str(),
                HANDSHAKE_DONE | HANDSHAKE_IDLE | HANDSHAKE_READY
            )
        {
            signal.kind = SignalKind::Wire;
        }
    }
    let _ = mm.add_signal(distributed_control::fabric_reset_signal(distributed));
    let reset_n = if distributed {
        distributed_control::FABRIC_RESET_N
    } else {
        HANDSHAKE_RST_N
    };
    mm.add_assign(ContinuousAssign::new(
        Expr::ident(HANDSHAKE_RST),
        Expr::logical_not(Expr::ident(reset_n)),
    ));
}
