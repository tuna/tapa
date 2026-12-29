//! Checked RTL interfaces for custom tasks and local controllers.

use std::collections::HashSet;

use tapa_ir::port::rtl_array_name;
use tapa_ir::port::ArgCategory;
use tapa_ir::{AxiChannel, Target, Task};
use tapa_protocol::{
    fifo_signals, frame_address_width, frame_signals, stream_data_wire_width, stream_port_name,
    task_handshake, template_stream_names, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK,
    HANDSHAKE_RST_N, HANDSHAKE_START,
};
use tapa_rtl::module::identifier;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::VerilogModule;

use crate::error::CodegenError;
use crate::instance_signals::CONTROLLER_HANDSHAKE;
use crate::passes::async_mmap;

/// Input streams carry a second FIFO interface for peek. An output's
/// extra input is either its peek value or an async address offset.
fn add_stream_ports(ports: &mut Vec<Port>, name: &str, extra: &str, writes: bool, width: u32) {
    ports.extend(fifo_signals(name, extra, writes).map(|(name, pin, _)| {
        Port::new(name, pin.direction.into(), Width::bits(pin.width(width)))
    }));
}

fn add_streams(ports: &mut Vec<Port>, port: &tapa_ir::Port) {
    let name = rtl_array_name(&port.name);
    let width = stream_data_wire_width(port.width).expect("checked stream port");
    let writes = port.cat.is_output_stream();
    let count = port.kernel_arg_count() as usize;
    for index in 0..count {
        let (name, peek) = template_stream_names(&name, count, index);
        add_stream_ports(ports, &name, &peek, writes, width);
    }
}

pub fn frame_ports(name: &str, port: &tapa_ir::Port, frame: u32) -> impl Iterator<Item = Port> {
    let name = tapa_ir::port::sanitize_array_name(name);
    let width = port.width;
    frame_signals(port.cat.is_output_stream())
        .iter()
        .map(move |&(suffix, dir, signal)| {
            let bits = signal.width(width, frame_address_width(frame));
            Port::new(format!("{name}{suffix}"), dir.into(), Width::bits(bits))
        })
}

fn add_async_mmap_ports(ports: &mut Vec<Port>, name: &str, data_width: u32) {
    let name = rtl_array_name(name);
    for channel in async_mmap::fifo_channels() {
        let info = crate::m_axi::channel_info(channel);
        let bits = async_mmap::payload_width(channel, data_width, AXI_ADDR_WIDTH);
        let width = match channel {
            AxiChannel::ReadAddress | AxiChannel::WriteAddress => bits,
            AxiChannel::ReadData | AxiChannel::WriteData | AxiChannel::WriteResponse => {
                stream_data_wire_width(bits).expect("checked async mmap port")
            }
        };
        add_stream_ports(
            ports,
            &stream_port_name(&format!("{name}_{}", info.fifo), ""),
            &format!("{name}_{}", info.fifo_extra),
            channel.flows_to_memory(),
            width,
        );
    }
}

fn handshake_port(pin: &str) -> Port {
    let direction = match pin {
        HANDSHAKE_CLK | HANDSHAKE_RST_N | HANDSHAKE_START => Direction::Input,
        _ => Direction::Output,
    };
    Port::new(pin, direction, None)
}

/// The local controller declares ready before idle.
pub fn fsm_shell(name: &str) -> Result<MutableModule, CodegenError> {
    let [start, done, ready, idle] = CONTROLLER_HANDSHAKE;
    let ports = [HANDSHAKE_CLK, HANDSHAKE_RST_N, start, done, ready, idle];
    shell(name, &ports.map(handshake_port))
}

/// Custom shells expose every formal. Check calls before expanding any arrays.
pub fn check_bindings(graph: &tapa_ir::Design) -> Result<(), tapa_ir::ParseError> {
    for (owner, task) in &graph.tasks {
        for (child, calls) in task.call_groups() {
            let Some(shell) = graph
                .tasks
                .get(child)
                .filter(|t| t.synth == tapa_ir::SynthTarget::Ignore)
            else {
                continue;
            };
            for (i, call) in calls.iter().enumerate() {
                let mut names = shell.ports.iter().flat_map(tapa_ir::Port::stream_names);
                if let Some(name) = names.find(|p| !call.args.contains_key(p.as_ref())) {
                    return Err(tapa_ir::ParseError::Schema {
                        path: format!("tasks.{owner}.tasks.{child}[{i}].args.{name}"),
                        message: format!("custom RTL port `{child}.{name}` has no binding"),
                    });
                }
            }
        }
    }
    Ok(())
}

/// The port-only Verilog module for a `target("ignore")` implementation.
pub fn task_shell(name: &str, task: &Task) -> Result<MutableModule, CodegenError> {
    let mut ports: Vec<_> = task_handshake().map(handshake_port).collect();
    for task_port in tapa_ir::port::kernel_ports(&task.ports) {
        match task_port.cat {
            ArgCategory::Scalar => ports.push(Port::new(
                rtl_array_name(&task_port.name),
                Direction::Input,
                Width::bits(task_port.width),
            )),
            ArgCategory::Istream
            | ArgCategory::Istreams
            | ArgCategory::Ostream
            | ArgCategory::Ostreams => add_streams(&mut ports, task_port),
            ArgCategory::Iframes | ArgCategory::Oframes => ports.extend(frame_ports(
                &task_port.name,
                task_port,
                task_port.frame.unwrap_or(1),
            )),
            ArgCategory::AsyncMmap => {
                add_async_mmap_ports(&mut ports, &task_port.name, task_port.width);
            }
            ArgCategory::Mmap => {
                for name in task_port.kernel_arg_names(Target::XilinxHls) {
                    ports.push(Port::new(
                        format!("{name}_offset"),
                        Direction::Input,
                        Width::bits(AXI_ADDR_WIDTH),
                    ));
                    ports.extend(crate::m_axi::build_m_axi_ports(
                        &name,
                        task_port.width,
                        AXI_ADDR_WIDTH,
                        AXI_ID_WIDTH,
                    ));
                }
            }
        }
    }

    shell(name, &ports)
}

/// A generated pin must have exactly one owner and survive parsing intact.
/// Recovery from a Verilog keyword can otherwise drop the entire interface.
fn shell(name: &str, ports: &[Port]) -> Result<MutableModule, CodegenError> {
    let invalid = |message| tapa_rtl::ParseError::ParseFailed {
        module: name.to_owned(),
        message,
    };
    let mut seen = HashSet::with_capacity(ports.len());
    for pin in ports {
        if !seen.insert(identifier(&pin.name)) {
            return Err(invalid(format!("duplicate generated port `{}`", pin.name)).into());
        }
    }
    let pins = tapa_rtl::port_declarations(ports);
    let module = VerilogModule::parse(&format!("module {name} (\n{pins});\nendmodule"))?;
    if module.name != name || module.ports != ports {
        return Err(invalid(
            "generated interface changed during parsing, check Verilog identifiers".into(),
        )
        .into());
    }
    Ok(MutableModule::from_interface(module))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{hmap_port, ignored, lanes, port, typed_mmap_port};
    use serde_json::Value;

    fn task(ports: impl IntoIterator<Item = Value>) -> Task {
        serde_json::from_value(ignored("Task", ports).1).unwrap()
    }

    #[test]
    fn generated_ports_cannot_shadow_one_another_or_disappear() {
        for scalar in ["ap_start", "mem_offset", "m_axi_mem_RDATA", "input"] {
            let task = task([
                typed_mmap_port("mem", "int*", 32),
                port("scalar", scalar, "int", 32),
            ]);
            let error = task_shell("Custom", &task).err().expect("invalid shell");
            let message = error.to_string();
            assert!(message.contains("Custom"), "{message}");
            if scalar != "input" {
                assert!(message.contains(scalar), "{message}");
            }
        }
    }

    #[test]
    fn stream_template_matches_hls_port_shape() {
        let task = task([
            port("istream", "a", "float", 32),
            port("ostream", "c", "float", 32),
            port("scalar", "n", "uint64_t", 64),
        ]);
        let template = task_shell("Add_Upper", &task).unwrap().emit().unwrap();
        assert!(template.contains("module Add_Upper"));
        assert!(template.contains("input wire [32:0] a_s_dout"));
        assert!(template.contains("input wire [32:0] a_peek_dout"));
        assert!(template.contains("output wire [32:0] c_s_din"));
        assert!(template.contains("input wire [32:0] c_peek"));
        assert!(template.contains("input wire [63:0] n"));
    }

    #[test]
    fn single_channel_hmap_template_remains_indexed() {
        let task = task([hmap_port("mem", 1)]);
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("input wire [63:0] mem_0_offset"));
        assert!(template.contains("output wire [63:0] m_axi_mem_0_ARADDR"));
        assert!(!template.contains(" m_axi_mem_ARADDR"));
    }

    #[test]
    fn single_channel_stream_bundle_uses_hls_base_name() {
        let task = task([
            lanes(port("istreams", "in", "float", 32), 1),
            lanes(port("ostreams", "out", "float", 32), 1),
        ]);
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("input wire [32:0] in_s_dout"));
        assert!(template.contains("output wire [32:0] out_s_din"));
        assert!(!template.contains("in_0_s_dout"));
        assert!(!template.contains("out_0_s_din"));
    }

    #[test]
    fn async_mmap_template_uses_fifo_channels() {
        let task = task([port("async_mmap", "mem", "float*", 32)]);
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("output wire [63:0] mem_read_addr_s_din"));
        assert!(template.contains("input wire [63:0] mem_read_addr_offset"));
        assert!(template.contains("input wire [32:0] mem_read_data_s_dout"));
        assert!(template.contains("output wire [32:0] mem_write_data_s_din"));
        assert!(template.contains("input wire [8:0] mem_write_resp_s_dout"));
        assert!(!template.contains("m_axi_mem_ARADDR"));
    }
}
