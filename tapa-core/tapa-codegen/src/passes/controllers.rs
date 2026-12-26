//! Local and distributed controllers differ in launch and release timing.
//! Both drive the same task handshake and store the same child state.
use tapa_ir::local_controller_instance_name;
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;

use super::{add_wire, passthrough};
use crate::instance_signals::InstanceSignals;

const START_Q: &str = "__tapa_start_q";
const DONE_Q: &str = "__tapa_done_q";

impl InstanceSignals<'_> {
    /// A detached child only consumes start and ready. A joined child also
    /// consumes the parent's release and holds its completion until then.
    pub(super) fn controller(
        &self,
        launch: Option<(&str, u32)>,
        reset_n: &str,
        completion: Option<&str>,
    ) -> ModuleInstance {
        let autorun = self.invocation.is_autorun();
        let mode = ParamArg::int("AUTORUN", autorun);
        let (name, params) = if launch.is_some() {
            let name = local_controller_instance_name(self.instance_name());
            (name, vec![mode])
        } else {
            let local = ParamArg::int("DISTRIBUTED", false);
            (self.name("state"), vec![mode, local])
        };
        let completion = completion.map_or_else(|| Expr::lit(""), Expr::ident);
        // Only distributed control packs start and release into Launch.
        let launch_bit = |index, local| match launch {
            None => Expr::ident(local),
            Some((signal, 1)) => Expr::ident(signal),
            Some((signal, _)) => Expr::index(Expr::ident(signal), Expr::int(index)),
        };
        // Detached local tasks must see exactly the launch accepted in
        // IDLE. Joined children already gate the parent's return to IDLE.
        let start = launch_bit(0, if autorun { START_Q } else { HANDSHAKE_START });
        let [release, done, idle] = if autorun {
            ["1'b0"; 3].map(Expr::lit)
        } else {
            [
                launch_bit(1, DONE_Q),
                self.expr(HANDSHAKE_DONE),
                self.expr(HANDSHAKE_IDLE),
            ]
        };
        ModuleInstance::new("tapa_local_controller", name)
            .with_params(params)
            .with_ports(vec![
                passthrough(HANDSHAKE_CLK),
                PortArg::signal("reset_n", reset_n),
                PortArg::new("launch_start", start),
                PortArg::new("launch_release", release),
                PortArg::new("child_done", done),
                PortArg::new("child_ready", self.expr(HANDSHAKE_READY)),
                PortArg::new("child_idle", idle),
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
