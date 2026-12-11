//! Port-only RTL shells for tasks implemented through custom RTL.

use tapa_ir::port::ArgCategory;
use tapa_ir::{AxiChannel, Target, Task};
use tapa_protocol::{
    frame_signal_width, frame_signals, stream_data_wire_width, stream_peek_port_name,
    stream_port_direction, stream_port_name, AXI_ADDR_WIDTH, AXI_ID_WIDTH, HANDSHAKE_CLK,
    HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST_N, HANDSHAKE_START,
    ISTREAM_SUFFIXES, OSTREAM_SUFFIXES, STREAM_DATA_SUFFIXES,
};
use tapa_rtl::module::sanitize_array_name;
use tapa_rtl::mutation::simple_port;
use tapa_rtl::port::{Direction, Port};

use crate::passes::{async_mmap, port_with_width};

/// Input streams carry a second FIFO interface for peek. An output's
/// extra input is either its peek value or an async address offset.
fn add_stream_ports(ports: &mut Vec<Port>, name: &str, extra: &str, writes: bool, width: u32) {
    let suffixes = if writes {
        OSTREAM_SUFFIXES
    } else {
        ISTREAM_SUFFIXES
    };
    let mut add_fifo = |base: &str| {
        for &suffix in suffixes {
            let direction = stream_port_direction(suffix).expect("protocol stream suffix");
            let bits = if STREAM_DATA_SUFFIXES.contains(&suffix) {
                width
            } else {
                1
            };
            ports.push(port_with_width(
                format!("{base}{suffix}"),
                direction.into(),
                bits,
            ));
        }
    };
    add_fifo(&stream_port_name(name, ""));
    if writes {
        ports.push(port_with_width(extra, Direction::Input, width));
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
        ports.push(port_with_width(
            format!("{name}{suffix}"),
            dir.into(),
            width,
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

/// Render the port-only Verilog module used as the starting point for a
/// `target("ignore")` custom RTL implementation.
#[must_use]
pub fn render_task_template(name: &str, task: &Task) -> String {
    let mut ports = vec![
        simple_port(HANDSHAKE_CLK, Direction::Input),
        simple_port(HANDSHAKE_RST_N, Direction::Input),
        simple_port(HANDSHAKE_START, Direction::Input),
        simple_port(HANDSHAKE_DONE, Direction::Output),
        simple_port(HANDSHAKE_IDLE, Direction::Output),
        simple_port(HANDSHAKE_READY, Direction::Output),
    ];

    for task_port in &task.ports {
        match task_port.cat {
            ArgCategory::Scalar => ports.push(port_with_width(
                sanitize_array_name(&task_port.name),
                Direction::Input,
                task_port.width,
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
                    ports.push(port_with_width(
                        format!("{name}_offset"),
                        Direction::Input,
                        AXI_ADDR_WIDTH,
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

    let body = ports
        .iter()
        .map(|p| format!("  {p}"))
        .collect::<Vec<_>>()
        .join(",\n");
    format!("module {name} (\n{body}\n);\nendmodule")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic leaf task. The module name is passed separately to
    /// `render_task_template`, so `readable_name` is inert here.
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
    fn stream_template_matches_hls_port_shape() {
        let task = task(&serde_json::json!([
            {"cat": "istream", "name": "a", "type": "float", "width": 32},
            {"cat": "ostream", "name": "c", "type": "float", "width": 32},
            {"cat": "scalar", "name": "n", "type": "uint64_t", "width": 64}
        ]));
        let template = render_task_template("Add_Upper", &task);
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
        let template = render_task_template("Custom", &task);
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
        let template = render_task_template("Custom", &task);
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
        let template = render_task_template("Custom", &task);
        assert!(template.contains("output wire [63:0] mem_read_addr_s_din"));
        assert!(template.contains("input wire [63:0] mem_read_addr_offset"));
        assert!(template.contains("input wire [32:0] mem_read_data_s_dout"));
        assert!(template.contains("output wire [32:0] mem_write_data_s_din"));
        assert!(template.contains("input wire [8:0] mem_write_resp_s_dout"));
        assert!(!template.contains("m_axi_mem_ARADDR"));
    }
}
