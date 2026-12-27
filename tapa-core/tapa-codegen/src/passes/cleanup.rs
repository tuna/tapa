//! HLS-artifact cleanup: the first mutation stage each upper task runs.

use tapa_protocol::{HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::Expr;
use tapa_rtl::module::is_handshake_output;
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::signal::SignalKind;

/// Strip the old HLS body and normalize the retained handshake declarations.
pub(super) fn cleanup_hls_artifacts(mm: &mut MutableModule) {
    mm.cleanup_hls_artifacts();
    mm.demote_output_port_regs_to_wires();
    for signal in &mut mm.inner.signals {
        if is_handshake_output(&signal.name) {
            signal.kind = SignalKind::Wire;
        }
    }
}

/// Drive the local active-high reset from the selected active-low source.
pub(super) fn drive_reset(
    mm: &mut Declarations<'_>,
    routed_reset: Option<String>,
) -> Result<(), tapa_rtl::BuilderError> {
    let attribute = mm.require_wire(HANDSHAKE_RST, 1)?;
    let reset_n = if let Some(name) = routed_reset {
        // Replicate the distributed fabric reset driver locally in each SLR.
        *attribute = Some("max_fanout = 256".to_owned());
        Expr::ident(name)
    } else {
        Expr::ident(HANDSHAKE_RST_N)
    };
    mm.drive(HANDSHAKE_RST, Expr::logical_not(reset_n));
    Ok(())
}
