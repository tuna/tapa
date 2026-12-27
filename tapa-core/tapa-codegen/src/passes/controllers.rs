//! Local and distributed controllers differ in launch and release timing.
//! Both drive the same task handshake and store the same child state.
use tapa_ir::{
    global_controller_instance_name, local_controller_instance_name, scope_controller_instance_name,
};
use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::Declarations;

use super::{add_wire, passthrough, DistributedControlPlan};
use crate::instance_signals::InstanceSignals;

const START_Q: &str = "__tapa_start_q";
const DONE_Q: &str = "__tapa_done_q";

impl InstanceSignals<'_> {
    /// A detached child only consumes start and ready. A joined child also
    /// consumes the parent's release and holds its completion until then.
    pub(super) fn controller(
        &self,
        launch: Option<(String, Option<String>)>,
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
        // Detached local tasks must see exactly the launch accepted in
        // IDLE. Joined children already gate the parent's return to IDLE.
        let (start, release) = launch.unwrap_or_else(|| {
            if autorun {
                (START_Q.to_owned(), None)
            } else {
                (HANDSHAKE_START.to_owned(), Some(DONE_Q.to_owned()))
            }
        });
        let [release, done, idle] = if let Some(pin) = release {
            [
                Expr::ident(pin),
                self.expr(HANDSHAKE_DONE),
                self.expr(HANDSHAKE_IDLE),
            ]
        } else {
            ["1'b0"; 3].map(Expr::lit)
        };
        ModuleInstance::new("tapa_local_controller", name)
            .with_params(params)
            .with_ports(vec![
                passthrough(HANDSHAKE_CLK),
                PortArg::signal("reset_n", reset_n),
                PortArg::signal("launch_start", start),
                PortArg::new("launch_release", release),
                PortArg::new("child_done", done),
                PortArg::new("child_ready", self.expr(HANDSHAKE_READY)),
                PortArg::new("child_idle", idle),
                PortArg::new("child_start", self.expr(HANDSHAKE_START)),
                PortArg::new("completion", completion),
            ])
    }
}

pub(super) enum GlobalController<'a> {
    Local,
    Root(&'a DistributedControlPlan<'a>),
    Scope(&'a DistributedControlPlan<'a>, &'a InstanceSignals<'a>),
}

impl GlobalController<'_> {
    /// A drained output ring is already idle. Include it in done, but
    /// only wait for joined children to clear during distributed release.
    pub(super) fn instantiate(
        self,
        module: &mut Declarations<'_>,
        completions: &[String],
        rings: &[super::rings::RingPins],
    ) -> Result<(), crate::error::CodegenError> {
        let scope = match self {
            Self::Scope(_, signals) => Some(signals),
            Self::Local | Self::Root(_) => None,
        };
        let owner = scope.map(InstanceSignals::instance_name);
        let [start, release] = match self {
            Self::Root(plan) | Self::Scope(plan, _) => {
                ["start", "release"].map(|pin| plan.signal(owner, pin))
            }
            Self::Local => [START_Q, DONE_Q].map(str::to_owned),
        };
        for pin in [&start, &release] {
            add_wire(module, pin, 1)?;
        }
        let joined = || completions.iter().map(Expr::ident);
        let done = Expr::all(joined().chain(super::rings::drained_signals(rings).map(Expr::ident)));
        let clear = if matches!(self, Self::Local) {
            Expr::lit("1'b1")
        } else {
            Expr::all(joined().map(Expr::logical_not))
        };
        let mut reset = Expr::lit("");
        let make = |name| ModuleInstance::new("tapa_global_controller", name);
        let controller = match self {
            Self::Local => {
                make("__tapa_state".into()).with_params(vec![ParamArg::int("DISTRIBUTED", false)])
            }
            Self::Scope(_, signals) => {
                make(scope_controller_instance_name(signals.instance_name()))
            }
            Self::Root(plan) => {
                // Only the root drives the fabric reset and owns the flush delay.
                let reset_name = plan.fabric_reset_n();
                add_wire(module, &reset_name, 1)?;
                reset = Expr::ident(reset_name);
                make(global_controller_instance_name().into())
                    .with_params(vec![ParamArg::int("FLUSH_CYCLES", plan.flush_cycles)])
            }
        };
        let handshake = |pin| {
            let signal = scope.map_or_else(|| Expr::ident(pin), |signals| signals.expr(pin));
            PortArg::new(pin, signal)
        };
        module.add_instance(controller.with_ports(vec![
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
        ]));
        Ok(())
    }
}
