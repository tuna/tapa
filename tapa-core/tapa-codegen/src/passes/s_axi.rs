//! Top-task `control_s_axi` instantiation.

use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, S_AXI_LITE_CTRL_PORTS, S_AXI_NAME};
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

    for port in &task.ports {
        let mut connect = |name: String, width| -> Result<(), tapa_rtl::BuilderError> {
            mm.require_wire(&name, width)?;
            ports.push(passthrough(name));
            Ok(())
        };
        if port.cat.is_scalar() {
            let name = tapa_rtl::module::sanitize_array_name(&port.name);
            connect(
                source.pins.scalar(&name).map_or(name, str::to_owned),
                port.width,
            )?;
        } else if port.cat.is_mmap_like() {
            for name in port.kernel_arg_names(tapa_ir::Target::XilinxHls) {
                connect(source.controls.offset(&name), tapa_protocol::AXI_ADDR_WIDTH)?;
            }
        } else if port.ring.is_some() {
            // Ring register wires are declared by the ring pass. The kernel
            // drives its valid pins high before connecting the data pins.
            let registers = super::rings::ring_registers(&source.controls, &port.name);
            for register in registers.iter().filter(|r| !r.host_writes) {
                ports.push(PortArg::new(
                    format!("{}_ap_vld", register.name),
                    Expr::lit("1'b1"),
                ));
            }
            ports.extend(registers.into_iter().map(|r| passthrough(r.name)));
        }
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
    mm.add_instance(inst);
    Ok(())
}
