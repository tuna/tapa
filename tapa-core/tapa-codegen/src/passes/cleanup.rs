//! HLS-artifact cleanup: the first mutation stage each upper task runs.

use tapa_protocol::{
    stream_peek_port_name, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST,
    HANDSHAKE_RST_N,
};
use tapa_rtl::builder::{ContinuousAssign, Expr};
use tapa_rtl::signal::SignalKind;

use super::distributed_control::{self, DistributedControlPlan};
use crate::state::views::{DesignView, ModuleTable};

/// Strip HLS artifacts from `task_name`'s module: clear the cached body text,
/// demote HLS `reg`s back to wires, normalize the fabric reset, and (top task
/// only) drop the istream peek ports the HLS module declares.
pub(super) fn cleanup_hls_artifacts(
    design: DesignView<'_>,
    modules: &mut ModuleTable<'_>,
    task_name: &str,
    is_top_task: bool,
    control_plan: Option<&DistributedControlPlan>,
) {
    let Some(mm) = modules.get_mut(task_name) else {
        return;
    };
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
    let _ = mm.add_signal(distributed_control::fabric_reset_signal(
        control_plan.is_some(),
    ));
    let reset_n = control_plan.map_or(HANDSHAKE_RST_N, |_| distributed_control::FABRIC_RESET_N);
    mm.add_assign(ContinuousAssign::new(
        Expr::ident(HANDSHAKE_RST),
        Expr::logical_not(Expr::ident(reset_n)),
    ));

    if !is_top_task {
        return;
    }
    // Array peek ports can place the index before or after _peek.
    let mut prefixes = Vec::new();
    for port in &design.design().tasks[task_name].ports {
        if port.cat.is_input_stream() {
            prefixes.push(stream_peek_port_name(&port.name, ""));
            if port.cat == tapa_ir::ArgCategory::Istreams {
                prefixes.extend(
                    (0..port.chan_count.unwrap_or(1)).map(|i| format!("{}_{i}_peek", port.name)),
                );
            }
        }
    }
    mm.inner
        .ports
        .retain(|port| !prefixes.iter().any(|prefix| port.name.starts_with(prefix)));
}
