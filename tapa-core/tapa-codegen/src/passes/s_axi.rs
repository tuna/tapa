//! Top-task `control_s_axi` instantiation.

use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST, S_AXI_LITE_CTRL_PORTS, S_AXI_NAME};
use tapa_rtl::builder::{Expr, ParamArg, PortArg};

use super::passthrough;
use crate::instance_signals::HANDSHAKE;
use crate::state::views::{DesignView, ModuleTable};

/// Instantiate the top-level `control_s_axi` slave. The
/// `top_instantiates_control_s_axi` predicate is staged by the driver
/// (its value cannot change between staging and this pass: no pass adds
/// or removes `s_axi_control_*` ports on the top module).
pub fn instantiate_top_control_s_axi(
    design: DesignView<'_>,
    modules: &mut ModuleTable<'_>,
    task_name: &str,
) {
    let design = design.design();
    let Some(task) = design.tasks.get(task_name) else {
        return;
    };
    let Some(mm) = modules.get_mut(task_name) else {
        return;
    };

    let mut ports = vec![
        PortArg::new("ACLK", Expr::ident(HANDSHAKE_CLK)),
        PortArg::new("ARESET", Expr::ident(HANDSHAKE_RST)),
        PortArg::new("ACLK_EN", Expr::lit("1'b1")),
    ];
    for &axi_port in S_AXI_LITE_CTRL_PORTS {
        ports.push(PortArg::new(
            axi_port,
            Expr::ident(format!("{S_AXI_NAME}_{axi_port}")),
        ));
    }
    ports.extend(HANDSHAKE.into_iter().chain(["interrupt"]).map(passthrough));

    for port in &task.ports {
        let mut connect = |name: String, width| {
            let _ = mm.add_signal(super::width_wire(&name, width));
            ports.push(passthrough(name));
        };
        if port.cat.is_scalar() {
            connect(
                tapa_rtl::module::sanitize_array_name(&port.name),
                port.width,
            );
        } else if port.cat.is_mmap_like() {
            for name in port.kernel_arg_names(tapa_ir::Target::XilinxHls) {
                connect(format!("{name}_offset"), tapa_protocol::AXI_ADDR_WIDTH);
            }
        } else if port.ring.is_some() {
            // Ring register wires are declared by the ring pass. The kernel
            // drives its valid pins high before connecting the data pins.
            let registers = super::rings::ring_registers(&port.name);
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
}
