//! Checked RTL interfaces for custom tasks and local controllers.

use std::collections::BTreeSet;

use tapa_ir::port::ArgCategory;
use tapa_ir::{AxiChannel, Target, Task};
use tapa_protocol::{
    frame_signal_width, frame_signals, stream_data_wire_width, stream_peek_port_name,
    stream_port_name, stream_ports, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK, HANDSHAKE_RST_N,
    HANDSHAKE_START,
};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::{Direction, Port, Width};
use tapa_rtl::VerilogModule;

use crate::error::CodegenError;
use crate::instance_signals::{task_handshake, CONTROLLER_HANDSHAKE};
use crate::passes::async_mmap;

/// Input streams carry a second FIFO interface for peek. An output's
/// extra input is either its peek value or an async address offset.
fn add_stream_ports(ports: &mut Vec<Port>, name: &str, extra: &str, writes: bool, width: u32) {
    let mut add_fifo = |base: &str| {
        ports.extend(stream_ports(writes).iter().map(|pin| {
            Port::new(
                format!("{base}{}", pin.suffix),
                pin.direction.into(),
                Width::bits(pin.width(width)),
            )
        }));
    };
    add_fifo(&stream_port_name(name, ""));
    if writes {
        ports.push(Port::new(extra, Direction::Input, Width::bits(width)));
    } else {
        add_fifo(extra);
    }
}

fn add_streams(ports: &mut Vec<Port>, port: &tapa_ir::Port) {
    let name = sanitize_array_name(&port.name);
    let peek = stream_peek_port_name(&name, "");
    let width = stream_data_wire_width(port.width).expect("checked stream port");
    let writes = port.cat.is_output_stream();
    let count = port.kernel_arg_count(Target::XilinxHls);
    // HLS indexes only multi-channel streams, with the peek index
    // following the peek marker.
    if count > 1 {
        for idx in 0..count {
            add_stream_ports(
                ports,
                &format!("{name}_{idx}"),
                &format!("{peek}_{idx}"),
                writes,
                width,
            );
        }
    } else {
        add_stream_ports(ports, &name, &peek, writes, width);
    }
}

pub fn add_frames_ports(
    ports: &mut Vec<Port>,
    name: &str,
    cat: ArgCategory,
    width: u32,
    frame: u32,
) {
    let name = sanitize_array_name(name);
    for &(suffix, dir, signal) in frame_signals(cat.is_output_stream()) {
        let width = frame_signal_width(signal, width, frame);
        ports.push(Port::new(
            format!("{name}{suffix}"),
            dir.into(),
            Width::bits(width),
        ));
    }
}

fn add_async_mmap_ports(ports: &mut Vec<Port>, name: &str, data_width: u32) {
    let name = sanitize_array_name(name);
    for channel in async_mmap::fifo_channels() {
        let stream = format!("{name}_{}", async_mmap::fifo_tag(channel));
        let (extra, width) = match channel {
            AxiChannel::ReadAddress | AxiChannel::WriteAddress => {
                (format!("{stream}_offset"), AXI_ADDR_WIDTH)
            }
            AxiChannel::ReadData | AxiChannel::WriteData | AxiChannel::WriteResponse => {
                let bits = if channel == AxiChannel::WriteResponse {
                    8
                } else {
                    data_width
                };
                let width = stream_data_wire_width(bits).expect("checked async mmap port");
                (stream_peek_port_name(&stream, ""), width)
            }
        };
        add_stream_ports(ports, &stream, &extra, channel.flows_to_memory(), width);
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

/// The port-only Verilog module for a `target("ignore")` implementation.
pub fn task_shell(name: &str, task: &Task) -> Result<MutableModule, CodegenError> {
    let mut ports: Vec<_> = task_handshake().map(handshake_port).collect();
    for task_port in &task.ports {
        match task_port.cat {
            ArgCategory::Scalar => ports.push(Port::new(
                sanitize_array_name(&task_port.name),
                Direction::Input,
                Width::bits(task_port.width),
            )),
            ArgCategory::Istream
            | ArgCategory::Istreams
            | ArgCategory::Ostream
            | ArgCategory::Ostreams => add_streams(&mut ports, task_port),
            ArgCategory::Iframes | ArgCategory::Oframes => add_frames_ports(
                &mut ports,
                &task_port.name,
                task_port.cat,
                task_port.width,
                task_port.frame.unwrap_or(1),
            ),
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
    let mut seen = BTreeSet::new();
    for pin in ports {
        if !seen.insert(&pin.name) {
            return Err(invalid(format!("duplicate generated port `{}`", pin.name)).into());
        }
    }
    let body = ports
        .iter()
        .map(|p| format!("  {p}"))
        .collect::<Vec<_>>()
        .join(",\n");
    let module = VerilogModule::parse(&format!("module {name} (\n{body}\n);\nendmodule"))?;
    if module.name != name || module.ports != ports {
        return Err(invalid(
            "generated interface changed during parsing, check Verilog identifiers".into(),
        )
        .into());
    }
    Ok(MutableModule::from_parsed(module))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic leaf task. The module name is passed separately to
    /// `task_shell`, so `readable_name` is inert here.
    fn task(ports: &serde_json::Value) -> Task {
        serde_json::from_value(serde_json::json!({
            "level": "lower",
            "srcs": ["Task.cpp"], "include_dirs": [], "defines": [],
            "synth": "ignore",
            "readable_name": "Task",
            "ports": ports,
            "tasks": {},
            "fifos": {}
        }))
        .unwrap()
    }

    #[test]
    fn generated_ports_cannot_shadow_one_another_or_disappear() {
        for scalar in ["ap_start", "mem_offset", "m_axi_mem_RDATA", "input"] {
            let task = task(&serde_json::json!([
                {"cat": "mmap", "name": "mem", "type": "int*", "width": 32},
                {"cat": "scalar", "name": scalar, "type": "int", "width": 32}
            ]));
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
        let task = task(&serde_json::json!([
            {"cat": "istream", "name": "a", "type": "float", "width": 32},
            {"cat": "ostream", "name": "c", "type": "float", "width": 32},
            {"cat": "scalar", "name": "n", "type": "uint64_t", "width": 64}
        ]));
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
        let task = task(&serde_json::json!([
            {"cat": "mmap", "name": "mem", "type": "float*", "width": 32,
             "chan_count": 1, "chan_size": 1024}
        ]));
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("input wire [63:0] mem_0_offset"));
        assert!(template.contains("output wire [63:0] m_axi_mem_0_ARADDR"));
        assert!(!template.contains(" m_axi_mem_ARADDR"));
    }

    #[test]
    fn single_channel_stream_bundle_uses_hls_base_name() {
        let task = task(&serde_json::json!([
            {"cat": "istreams", "name": "in", "type": "float", "width": 32,
             "chan_count": 1},
            {"cat": "ostreams", "name": "out", "type": "float", "width": 32,
             "chan_count": 1}
        ]));
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("input wire [32:0] in_s_dout"));
        assert!(template.contains("output wire [32:0] out_s_din"));
        assert!(!template.contains("in_0_s_dout"));
        assert!(!template.contains("out_0_s_din"));
    }

    #[test]
    fn async_mmap_template_uses_fifo_channels() {
        let task = task(&serde_json::json!([
            {"cat": "async_mmap", "name": "mem", "type": "float*", "width": 32}
        ]));
        let template = task_shell("Custom", &task).unwrap().emit().unwrap();
        assert!(template.contains("output wire [63:0] mem_read_addr_s_din"));
        assert!(template.contains("input wire [63:0] mem_read_addr_offset"));
        assert!(template.contains("input wire [32:0] mem_read_data_s_dout"));
        assert!(template.contains("output wire [32:0] mem_write_data_s_din"));
        assert!(template.contains("input wire [8:0] mem_write_resp_s_dout"));
        assert!(!template.contains("m_axi_mem_ARADDR"));
    }
}
