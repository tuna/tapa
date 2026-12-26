//! Local and distributed controllers differ in launch and release timing.
//! Both drive the same task handshake and store the same child state.
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;

use super::{add_wire, passthrough};
use crate::instance_signals::InstanceSignals;

pub(super) const START_Q: &str = "__tapa_start_q";
pub(super) const DONE_Q: &str = "__tapa_done_q";

impl InstanceSignals<'_> {
    /// A detached child only consumes start and ready. A joined child also
    /// consumes the parent's release and holds its completion until then.
    pub(super) fn controller(
        &self,
        name: String,
        reset_n: &str,
        start: Expr,
        release: Expr,
        completion: Expr,
    ) -> ModuleInstance {
        let joined = |value| {
            if self.invocation.is_autorun() {
                Expr::lit("1'b0")
            } else {
                value
            }
        };
        ModuleInstance::new("tapa_local_controller", name)
            .with_params(vec![ParamArg::int("AUTORUN", self.invocation.is_autorun())])
            .with_ports(vec![
                passthrough(HANDSHAKE_CLK),
                PortArg::signal("reset_n", reset_n),
                PortArg::new("launch_start", start),
                PortArg::new("launch_release", joined(release)),
                PortArg::new("child_done", joined(self.expr(HANDSHAKE_DONE))),
                PortArg::new("child_ready", self.expr(HANDSHAKE_READY)),
                PortArg::new("child_idle", joined(self.expr(HANDSHAKE_IDLE))),
                PortArg::new("child_start", self.expr(HANDSHAKE_START)),
                PortArg::new("completion", completion),
            ])
    }
}

pub(super) fn global_ports(
    scope: Option<&InstanceSignals<'_>>,
    done: Expr,
    clear: Expr,
    start: &str,
    release: &str,
    reset: Expr,
) -> Vec<PortArg> {
    let handshake = |pin| {
        let signal = scope.map_or_else(|| Expr::ident(pin), |signals| signals.expr(pin));
        PortArg::new(pin, signal)
    };
    vec![
        passthrough(HANDSHAKE_CLK),
        passthrough(HANDSHAKE_RST_N),
        handshake(HANDSHAKE_START),
        PortArg::new("children_done", done),
        PortArg::new("children_clear", clear),
        PortArg::signal("launch_start", start),
        PortArg::signal("launch_release", release),
        PortArg::new("fabric_reset_n", reset),
        handshake(HANDSHAKE_DONE),
        handshake(HANDSHAKE_READY),
        handshake(HANDSHAKE_IDLE),
    ]
}

pub(super) fn add_global(
    module: &mut Declarations<'_>,
    completions: &[String],
) -> Result<(), crate::error::CodegenError> {
    for name in [START_Q, DONE_Q] {
        add_wire(module, name, 1)?;
    }
    module.add_instance(
        ModuleInstance::new("tapa_global_controller", "__tapa_state")
            .with_params(vec![ParamArg::int("DISTRIBUTED", false)])
            .with_ports(global_ports(
                None,
                Expr::all(completions.iter().map(Expr::ident)),
                Expr::lit("1'b1"),
                START_Q,
                DONE_Q,
                Expr::lit(""),
            )),
    );
    Ok(())
}
