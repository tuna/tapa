//! End-to-end Vivado integration. Same gating as `integration_hls`.

mod common;

use tapa_xilinx::{run_vivado, LocalToolRunner, SshSession, ToolInvocation};

#[test]
#[ignore = "requires real vivado or configured remote host"]
fn vivado_runs_minimal_tcl() {
    if common::should_skip_without_env() {
        eprintln!("integration_vivado: no Xilinx env; skipping");
        return;
    }
    let tcl = "puts \"vivado-integration-ok\"\nexit\n";
    let inv = ToolInvocation::new("vivado");
    if let Some(cfg) = common::has_remote_config() {
        let session = SshSession::new(cfg);
        session.ensure_established().expect("ssh setup");
        let out = run_vivado(&session, tcl, inv).expect("vivado run");
        assert!(
            out.stdout.contains("vivado-integration-ok"),
            "stdout={}",
            out.stdout
        );
    } else {
        let runner = LocalToolRunner::new();
        let out = run_vivado(&runner, tcl, inv).expect("vivado run");
        assert!(out.stdout.contains("vivado-integration-ok"));
    }
}
