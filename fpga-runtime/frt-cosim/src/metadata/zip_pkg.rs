use super::{ArgKind, ArgSpec, KernelSpec, Mode, StreamDir, StreamProtocol};

use crate::error::{CosimError, Result};
use tapa_ir::port::{rtl_array_name, ArgCategory, Port};
use tapa_ir::{Target, TaskGraph, TaskLevel};

/// Older archives and custom RTL have only the declarations themselves.
pub(crate) fn fifo_bindings(spec: &KernelSpec) -> Result<tapa_ir::port::HlsFifos> {
    if spec.mode == Mode::Hls {
        if let Some(path) = spec.verilog_files.iter().find(|path| {
            path.file_stem()
                .is_some_and(|name| name == spec.top_name.as_str())
        }) {
            let path = path.with_extension(tapa_ir::port::FIFO_BINDINGS_EXTENSION);
            if path.try_exists()? {
                return serde_json::from_slice(&std::fs::read(path)?).map_err(CosimError::metadata);
            }
        }
    }
    Ok(tapa_ir::port::HlsFifos::new())
}

/// Project the packed task graph into the flat kernel argument list.
///
/// The top task's `ports` expand into one or more kernel arguments each,
/// numbered in declaration order — that numbering is the kernel ABI the
/// simulator binds against, so the order here is load-bearing.
pub fn spec_from_task_graph(graph: &TaskGraph) -> Result<KernelSpec> {
    let top_task = graph.tasks.get(&graph.top).ok_or_else(|| {
        CosimError::Metadata(format!(
            "top task `{}` is missing from the task graph",
            graph.top
        ))
    })?;

    tapa_ir::port::checked_kernel_arg_count(&top_task.ports, Target::XilinxHls)
        .map_err(CosimError::Metadata)?;
    let controls = top_task.control_names();
    let mut args = Vec::new();
    for port in &top_task.ports {
        let width = port.width;
        let kind = match port.cat {
            ArgCategory::Scalar => ArgKind::Scalar { width },
            ArgCategory::Mmap | ArgCategory::AsyncMmap => {
                if port.chan_count == Some(0) {
                    return Err(CosimError::Metadata(format!(
                        "hmap channel count is 0 for argument '{}'",
                        rtl_array_name(&port.name)
                    )));
                }
                ArgKind::Mmap {
                    data_width: width,
                    addr_width: required_cosim_metadata(
                        port.mmap_addr_width,
                        port,
                        "mmap_addr_width",
                    )?,
                }
            }
            ArgCategory::Istream
            | ArgCategory::Ostream
            | ArgCategory::Istreams
            | ArgCategory::Ostreams => ArgKind::Stream {
                width,
                depth: required_cosim_metadata(port.stream_depth, port, "stream_depth")?,
                dir: stream_dir(port),
                protocol: StreamProtocol::ApFifo,
            },
            // A frame port never reaches a kernel boundary (graph
            // validation); this backstops hand-built archives.
            ArgCategory::Iframes | ArgCategory::Oframes => {
                return Err(CosimError::Metadata(format!(
                    "unsupported port category '{}'",
                    port.cat.as_str()
                )));
            }
        };
        let template = (top_task.synth == tapa_ir::SynthTarget::Ignore && port.cat.is_stream())
            .then(|| rtl_array_name(&port.name));
        let names = controls.kernel_arg_names(port, Target::XilinxHls);
        let count = names.len();
        for (index, name) in names.enumerate() {
            let id = u32::try_from(args.len()).expect("checked argument span");
            let mut arg = ArgSpec::new(id, name, kind.clone());
            // TAPA fixes an upper task's bus name and presents its address
            // to HLS as a scalar. A leaf gives HLS the pointer itself.
            arg.port = if top_task.level == TaskLevel::Upper && matches!(kind, ArgKind::Mmap { .. })
            {
                Some(arg.memory_port(&arg.name).into_owned())
            } else {
                template
                    .as_deref()
                    .map(|base| tapa_protocol::template_stream_names(base, count, index).0)
            };
            args.push(arg);
        }
    }

    Ok(KernelSpec::new(graph.top.clone(), Mode::Hls, args))
}

fn required_cosim_metadata<T>(value: Option<T>, port: &Port, field: &str) -> Result<T> {
    value.ok_or_else(|| {
        CosimError::Metadata(format!(
            "port '{}' has no {field}; archive predates cosim port metadata; re-run `tapa pack`",
            rtl_array_name(&port.name)
        ))
    })
}

/// Direction of a stream port, from its category.
fn stream_dir(port: &Port) -> StreamDir {
    if port.cat.is_output_stream() {
        StreamDir::Out
    } else {
        StreamDir::In
    }
}
