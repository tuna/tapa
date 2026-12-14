//! Top-task `control_s_axi` instantiation.

use tapa_protocol::{
    HlsPins, PortDir, HANDSHAKE_CLK, HANDSHAKE_RST, S_AXI_LITE_CTRL_PORTS, S_AXI_NAME,
};
use tapa_rtl::builder::{Expr, ParamArg, PortArg};

use super::passthrough;
use crate::instance_signals::HANDSHAKE;

/// Instantiate the top-level `control_s_axi` slave. The
/// `top_instantiates_control_s_axi` predicate is staged by the driver
/// (its value cannot change between staging and this pass: no pass adds
/// or removes `s_axi_control_*` ports on the top module).
pub fn instantiate_top_control_s_axi(
    task_name: &str,
    task: &tapa_ir::Task,
    source: &super::ModulePorts<'_>,
    mm: &mut tapa_rtl::mutation::MutableModule,
) -> Result<(), tapa_rtl::BuilderError> {
    let mut ports = vec![
        PortArg::signal("ACLK", HANDSHAKE_CLK),
        PortArg::signal("ARESET", HANDSHAKE_RST),
        PortArg::new("ACLK_EN", Expr::lit("1'b1")),
    ];
    for &axi_port in S_AXI_LITE_CTRL_PORTS {
        ports.push(PortArg::signal(
            axi_port,
            format!("{S_AXI_NAME}_{axi_port}"),
        ));
    }
    ports.extend(HANDSHAKE.into_iter().chain(["interrupt"]).map(passthrough));

    let inputs = crate::state::control_inputs(task, &source.controls);
    let counters: Vec<_> = task
        .ports
        .iter()
        .filter(|p| p.ring.is_some())
        .flat_map(|p| source.controls.ring_registers(&p.name))
        .collect();
    // HLS ties the shell's kernel-written counters to constants. Their
    // valid signals still carry the exact spelling of each data pin.
    let signals = source.module.signals.iter().filter_map(|s| {
        let name = match s.kind {
            tapa_rtl::signal::SignalKind::Wire => s.name.as_str(),
            tapa_rtl::signal::SignalKind::Reg => s.name.strip_suffix("_ap_vld")?,
        };
        Some((name, Some(PortDir::Input)))
    });
    let names = inputs
        .iter()
        .map(|(name, _)| name.as_str())
        .chain(counters.iter().map(|r| r.name.as_str()));
    let pins = HlsPins::new(names, signals, |_, _, _| None);
    let mut declarations = mm.declarations();
    for (name, width) in &inputs {
        let wire = source.pins.scalar(name).unwrap_or(name);
        declarations.require_wire(wire, *width)?;
        ports.push(PortArg::signal(pins.scalar(name).unwrap_or(name), wire));
    }
    for register in &counters {
        let pin = pins.scalar(&register.name).unwrap_or(&register.name);
        if !register.host_writes {
            ports.push(PortArg::new(format!("{pin}_ap_vld"), Expr::lit("1'b1")));
        }
        ports.push(PortArg::signal(pin, &register.name));
    }

    let inst = tapa_rtl::builder::ModuleInstance::new(
        format!("{task_name}_control_s_axi"),
        "control_s_axi_U",
    )
    .with_params(vec![
        ParamArg::new(
            "C_S_AXI_ADDR_WIDTH",
            Expr::ident("C_S_AXI_CONTROL_ADDR_WIDTH"),
        ),
        ParamArg::new(
            "C_S_AXI_DATA_WIDTH",
            Expr::ident("C_S_AXI_CONTROL_DATA_WIDTH"),
        ),
    ])
    .with_ports(ports);
    declarations.add_instance(inst);
    Ok(())
}
