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
        let mut done =
            Expr::all(joined().chain(super::rings::drained_signals(rings).map(Expr::ident)));
        let mut clear = if matches!(self, Self::Local) {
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
                let done_name = plan.signal(None, "children_done");
                let clear_name = plan.signal(None, "children_clear");
                let reset_name = plan.fabric_reset_n();
                for name in [&done_name, &clear_name, &reset_name] {
                    add_wire(module, name, 1)?;
                }
                module.drive(&done_name, done);
                module.drive(&clear_name, clear);
                done = Expr::ident(done_name);
                clear = Expr::ident(clear_name);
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
