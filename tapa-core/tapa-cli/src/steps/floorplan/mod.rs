//! `tapa floorplan` — coarse-grained floorplanning between `synth` and `pack`.
//!
//! Loads the synthesized work state, plans a placement with `tapa-floorplan`,
//! stores the resulting [`FloorplanResult`](tapa_ir::FloorplanResult) back into
//! `tapa.json`, and writes the pblock constraints to `<work_dir>/floorplan.xdc`.
//! Its presence in the state switches codegen and `pack` onto the floorplanned
//! path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use clap::{Parser, ValueEnum};
use tapa_codegen::rtl_state::DirectMmapInterface;
use tapa_floorplan::{
    dse::{explore_with_stream_widths, DseCandidate, DseOptions},
    plan_with_stream_widths, ControlInterface, MemoryInterface, PartitionStrategy, PlanInputs,
    PlanOptions,
};
use tapa_ir::transforms::flatten_with_origins;
use tapa_ir::{MemoryBindings, PipelineScheme, WorkState};
use tapa_xilinx::connectivity::parse_vitis_config;

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::{json, work as work_io};
use crate::steps::synth::rtl_codegen::{collect_hdl_inputs, prepare_rtl_state, stage_rtl_tree};

mod implementation;

/// Name of the emitted pblock constraints file in the work directory.
pub(crate) const FLOORPLAN_XDC: &str = "floorplan.xdc";
/// Name of the exact Vitis connectivity input staged with a floorplan.
pub(crate) const FLOORPLAN_CONNECTIVITY: &str = "floorplan-connectivity.ini";

/// Use the same flattened top as RTL generation in every XDC render.
fn render_xdc(result: &tapa_ir::FloorplanResult, design: &tapa_ir::Design) -> Result<String> {
    let top = design.tasks.get(&design.top).ok_or_else(|| {
        CliError::Floorplan(format!("missing flattened top task `{}`", design.top))
    })?;
    tapa_floorplan::render_xdc_with_top(result, top)
        .map_err(|error| CliError::Floorplan(error.to_string()))
}

/// The planner and every implementation use the same connectivity snapshot.
/// Release the parsed assignments once the direct interfaces have banks.
fn read_connectivity(
    path: Option<&Path>,
    top: &str,
    interfaces: Vec<DirectMmapInterface>,
    slash: Option<(&tapa_xilinx::SlashPlatform, &Path, &tapa_ir::Design)>,
) -> Result<(Vec<MemoryInterface>, Option<Vec<u8>>)> {
    let Some(path) = path else {
        if interfaces.is_empty() {
            return Ok((Vec::new(), None));
        }
        let entries = interfaces
            .iter()
            .map(|i| format!("sp={top}.{}:<bank>", i.endpoint.top_port))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(CliError::InvalidArg(format!(
            "floorplanning direct M-AXI ports requires `--connectivity` with {entries}",
        )));
    };

    let file = path.display();
    let bytes = fs_err::read(path).map_err(|error| {
        CliError::InvalidArg(format!("cannot read connectivity file `{file}`: {error}"))
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        CliError::InvalidArg(format!("connectivity file `{file}` is not UTF-8: {error}"))
    })?;
    let bindings = if let Some((platform, work, design)) = slash {
        let mut ports = interfaces
            .iter()
            .map(|interface| tapa_xilinx::KernelXmlPort {
                name: interface.endpoint.top_port.clone(),
                category: tapa_xilinx::PortCategory::MAxi,
                width: interface.data_width,
                port: String::new(),
                ctype: String::new(),
            })
            .collect::<Vec<_>>();
        let parse =
            |ports: &[_]| tapa_xilinx::connectivity::parse_slash_config(text, top, ports, platform);
        // Preserve direct names, including jobs without a published RTL tree.
        // Vivado aliases come from the actual top declarations, never a suffix guess.
        parse(&ports).or_else(|original| {
            crate::steps::pack::vitis_packaging::project_master_aliases(
                &work.join("rtl"),
                design,
                &mut ports,
            )
            .map_err(|_| original)?;
            parse(&ports)
        })
    } else {
        parse_vitis_config(text).map_err(|error| error.to_string())
    }
    .map_err(|error| {
        CliError::InvalidArg(format!("invalid connectivity file `{file}`: {error}"))
    })?;
    Ok((memory_plan_inputs(top, interfaces, &bindings)?, Some(bytes)))
}

fn memory_plan_inputs(
    top: &str,
    interfaces: Vec<DirectMmapInterface>,
    bindings: &MemoryBindings,
) -> Result<Vec<MemoryInterface>> {
    let ports = || interfaces.iter().map(|i| i.endpoint.top_port.as_str());
    // Match exact logical names in source order, then build the plan in
    // interface order. Both determine which error is reported first.
    let mut banks = vec![None; interfaces.len()];
    let mut slots = ports().zip(&mut banks).collect::<HashMap<_, _>>();
    for binding in bindings.iter() {
        let endpoint = &binding.endpoint;
        let Some(bank) = slots
            .remove(endpoint.port.as_str())
            .filter(|_| endpoint.kernel == top)
        else {
            let detail = if interfaces.is_empty() {
                "the kernel has no direct M-AXI ports".to_owned()
            } else {
                format!(
                    "direct M-AXI ports are `{}`",
                    ports().collect::<Vec<_>>().join("`, `")
                )
            };
            return Err(CliError::InvalidArg(format!(
                "connectivity binding `{endpoint}` does not name a direct M-AXI port of kernel `{top}`; {detail}"
            )));
        };
        *bank = Some(binding.bank);
    }

    let missing = |endpoint: &tapa_ir::AxiEndpoint| {
        CliError::InvalidArg(format!(
            "connectivity is missing `sp={top}.{}:<bank>` for direct M-AXI endpoint `{}.{}`",
            endpoint.top_port, endpoint.instance, endpoint.port,
        ))
    };
    interfaces
        .into_iter()
        .zip(banks)
        .map(|(interface, bank)| {
            let endpoint = interface.endpoint;
            let bank = bank.ok_or_else(|| missing(&endpoint))?;
            Ok(MemoryInterface {
                endpoint,
                bank,
                channel_widths: interface.channel_widths,
                bridge_instance: interface.bridge_instance,
            })
        })
        .collect()
}

/// Replace the active floorplan marker only after all dependent outputs are
/// ready. Removing an earlier marker first prevents `pack` from consuming RTL
/// or state left partially updated by a failed regeneration.
fn publish_floorplan_after_update(
    work_dir: &Path,
    xdc: &str,
    connectivity: Option<&[u8]>,
    update: impl FnOnce() -> Result<()>,
) -> Result<()> {
    for file_name in [
        FLOORPLAN_XDC,
        FLOORPLAN_CONNECTIVITY,
        implementation::IMPLEMENTATION_TIMING_REPORT,
        implementation::IMPLEMENTATION_METRICS,
    ] {
        match fs_err::remove_file(work_dir.join(file_name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    update()?;
    if let Some(bytes) = connectivity {
        json::write_bytes_atomic(work_dir, FLOORPLAN_CONNECTIVITY, bytes)?;
    }
    // This is deliberately last: its presence is the publication marker that
    // all dependent RTL, state, and optional connectivity are ready.
    json::write_bytes_atomic(work_dir, FLOORPLAN_XDC, xdc.as_bytes())
}

/// CLI spelling of [`PipelineScheme`], with `snake_case` values matching the
/// contract's serde tags.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum PpScheme {
    Single,
    Double,
    SingleHDoubleV,
}

impl From<PpScheme> for PipelineScheme {
    fn from(scheme: PpScheme) -> Self {
        match scheme {
            PpScheme::Single => Self::Single,
            PpScheme::Double => Self::Double,
            PpScheme::SingleHDoubleV => Self::SingleHDoubleV,
        }
    }
}

/// Placement subdivision schedule exposed by the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum PartitionMode {
    /// Select flat or multilevel placement with the built-in heuristic.
    Auto,
    /// Place directly into atomic slots with one ILP.
    Flat,
    /// Place into rows first, then refine jointly into atomic slots.
    MultiLevel,
}

impl From<PartitionMode> for PartitionStrategy {
    fn from(mode: PartitionMode) -> Self {
        match mode {
            PartitionMode::Auto => Self::Auto,
            PartitionMode::Flat => Self::Flat,
            PartitionMode::MultiLevel => Self::MultiLevel,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "floorplan",
    about = "Coarse-grained floorplan the synthesized design."
)]
pub struct FloorplanArgs {
    /// Per-slot resource utilization target for a non-DSE plan; raised on infeasibility.
    #[arg(
        long = "usage-limit",
        default_value_t = PlanOptions::default().usage_limit,
        value_parser = parse_usage_limit,
        conflicts_with = "dse"
    )]
    pub usage_limit: f64,

    /// Placement subdivision schedule.
    #[arg(
        long = "partition-strategy",
        value_enum,
        default_value_t = PartitionMode::Auto
    )]
    pub partition_strategy: PartitionMode,

    /// How pipeline registers are distributed across a crossing's route.
    #[arg(long = "pp-scheme", value_enum, default_value_t = PpScheme::Double)]
    pub pp_scheme: PpScheme,

    /// Time limit for a single ILP solve, in seconds. A plan runs several.
    #[arg(
        long = "max-seconds",
        default_value_t = PlanOptions::default().max_seconds,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub max_seconds: u64,

    /// Vitis link configuration containing memory `sp=` assignments.
    #[arg(long = "connectivity", value_name = "FILE")]
    pub connectivity: Option<PathBuf>,

    /// Run hardware implementation and report the achieved kernel frequency.
    #[arg(long = "run-impl")]
    pub run_impl: bool,

    /// Explore exact logic-utilization caps and keep the highest-frequency implementation.
    #[arg(long = "dse")]
    pub dse: bool,

    /// Lowest exact logic-utilization cap explored by `--dse`.
    #[arg(
        long = "dse-min",
        default_value_t = DseOptions::default().min,
        value_parser = parse_usage_limit,
        requires = "dse"
    )]
    pub dse_min: f64,

    /// Highest and first exact logic-utilization cap explored by `--dse`.
    #[arg(
        long = "dse-max",
        default_value_t = DseOptions::default().max,
        value_parser = parse_usage_limit,
        requires = "dse"
    )]
    pub dse_max: f64,

    /// Nominal utilization-cap decrease between DSE attempts.
    #[arg(
        long = "dse-step",
        default_value_t = DseOptions::default().step,
        value_parser = parse_usage_limit,
        requires = "dse"
    )]
    pub dse_step: f64,

    /// Maximum number of candidate package/link jobs run concurrently.
    #[arg(
        long = "dse-jobs",
        default_value_t = 1,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..),
        requires = "dse"
    )]
    pub dse_jobs: usize,

    /// Parallel Vivado synthesis jobs (`--vivado.synth.jobs`) for each
    /// implementation link. The default of 2 trades host memory for faster
    /// multi-kernel synthesis; lower it on memory-constrained hosts.
    #[arg(long = "vivado-threads", default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..))]
    pub vivado_threads: u32,

    #[command(flatten)]
    pub programs: crate::steps::link::ToolPrograms,
}

fn parse_usage_limit(value: &str) -> std::result::Result<f64, String> {
    let options = PlanOptions {
        usage_limit: value
            .parse()
            .map_err(|_| format!("usage limit `{value}` is not a number"))?,
        ..PlanOptions::default()
    };
    options
        .validate()
        .map_err(|_| format!("usage limit must be finite and in the range (0, 1], got {value}"))?;
    Ok(options.usage_limit)
}

fn validated_options(args: &FloorplanArgs) -> Result<(PlanOptions, Option<DseOptions>)> {
    let options = PlanOptions {
        usage_limit: args.usage_limit,
        max_seconds: args.max_seconds,
        partition_strategy: args.partition_strategy.into(),
        scheme: args.pp_scheme.into(),
        ..PlanOptions::default()
    };
    options
        .validate()
        .map_err(|error| CliError::InvalidArg(error.to_string()))?;
    let dse = args.dse.then_some(DseOptions {
        min: args.dse_min,
        max: args.dse_max,
        step: args.dse_step,
    });
    if let Some(dse) = dse {
        dse.validate()
            .map_err(|error| CliError::InvalidArg(error.to_string()))?;
    }
    Ok((options, dse))
}

fn plan_implementation_candidates(
    state: &WorkState,
    options: &PlanOptions,
    inputs: &PlanInputs,
    dse: Option<DseOptions>,
    width: &tapa_floorplan::StreamDataWidth<'_>,
) -> Result<Vec<implementation::Attempt<implementation::PlannedCandidate>>> {
    use implementation::{CandidateCaps, CandidateDiagnostic, PlannedCandidate};
    let Some(dse) = dse else {
        let floorplan = plan_with_stream_widths(state, options, inputs, width)
            .map_err(|error| CliError::Floorplan(error.to_string()))?;
        return Ok(vec![Ok(PlannedCandidate {
            index: 0,
            caps: CandidateCaps::Relaxing(options.usage_limit),
            realized_max_utilization: implementation::realized_max_utilization(&floorplan)?,
            floorplan,
        })]);
    };

    let explored = explore_with_stream_widths(state, options, inputs, &dse, width)
        .map_err(|error| CliError::Floorplan(error.to_string()))?;
    Ok(explored
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| match candidate {
            DseCandidate::Feasible {
                caps,
                max_utilization,
                floorplan,
            } => Ok(PlannedCandidate {
                index,
                caps: CandidateCaps::Exact(caps),
                realized_max_utilization: max_utilization,
                floorplan,
            }),
            DseCandidate::Infeasible { caps } => Err(CandidateDiagnostic::infeasible(index, caps)),
        })
        .collect())
}

pub fn run(args: &FloorplanArgs, ctx: &CliContext) -> Result<()> {
    run_from(args, ctx, None).map(drop)
}

pub(crate) fn run_from(
    args: &FloorplanArgs,
    ctx: &CliContext,
    previous: Option<WorkState>,
) -> Result<WorkState> {
    let (options, dse) = validated_options(args)?;
    let mut state = work_io::resume(&ctx.work_dir, previous)?;
    if !state.flow.synthed {
        return Err(CliError::Floorplan(
            "run `synth` before `floorplan`: the placement needs per-task areas".into(),
        ));
    }
    // Planning produces a replacement. Release any old placement before
    // preparing shared package inputs, keeping the checkpoint intact on disk.
    state.floorplan = None;
    // Reject program flags for the other backend even without implementation.
    let implementation_target = if args.run_impl || dse.is_some() {
        Some(implementation::validate_target(&state, args)?)
    } else {
        match state.graph.target {
            tapa_ir::Target::XilinxSlash => {
                args.programs.slash()?;
            }
            tapa_ir::Target::XilinxVitis | tapa_ir::Target::XilinxHls => {
                args.programs.vitis()?;
            }
        }
        None
    };

    // Plan the same PL graph that synth built. Keep the source graph and
    // host execution plan intact when publishing the result.
    let (partition, projected) = crate::aie::split(&state)?;
    if partition.is_some() && projected.is_none() {
        return Err(CliError::Floorplan(
            "the top runs on the AI Engine and has no PL kernel to floorplan".into(),
        ));
    }
    if partition.is_some() && implementation_target.is_some() && state.flow.skip_aie {
        return Err(CliError::InvalidArg(
            "implementing a mixed design requires the AI Engine graph; run `tapa synth` without `--skip-aie`".into(),
        ));
    }
    let (mut state, (result, implemented, xdc, rtl, connectivity)) =
        implementation::with_package_state(state, implementation_target.is_some(), |state| {
            let design = projected.as_ref().unwrap_or(&state.graph);
            let projection = flatten_with_origins(design)
                .map_err(|e| CliError::Floorplan(format!("cannot flatten the task graph: {e}")))?;
            let hdl_inputs = collect_hdl_inputs(&ctx.work_dir, design)?;
            let rtl_state = prepare_rtl_state(design, &hdl_inputs, Some(projection))?;
            let top = &rtl_state.data_design().top;

            let interfaces = rtl_state.interfaces();
            let widths = |fifo: &tapa_ir::FifoBindings<'_>| interfaces.stream_data_width(fifo);
            let platform = state.flow.platform.as_deref();
            let slash = platform.and_then(tapa_xilinx::find_slash_platform);
            let (memory, connectivity) = read_connectivity(
                args.connectivity.as_deref(),
                top,
                interfaces
                    .direct_mmap_interfaces(top)
                    .map_err(|error| CliError::Floorplan(error.to_string()))?,
                slash.map(|platform| (platform, ctx.work_dir.as_path(), design)),
            )?;
            let inputs = PlanInputs {
                memory,
                projection: rtl_state.flat_projection.as_ref(),
                control: rtl_state
                    .supports_distributed_control()
                    .then(|| ControlInterface {
                        has_s_axi_control: rtl_state.top_instantiates_control_s_axi(),
                    }),
            };

            let (result, implemented) = if let Some(target) = implementation_target.as_ref() {
                let candidates =
                    plan_implementation_candidates(state, &options, &inputs, dse, &widths)?;
                let (plan, winner) = ctx.with_tool_runner(|runner| {
                    implementation::Implementation {
                        runner,
                        work_dir: &ctx.work_dir,
                        state,
                        partition: partition.as_ref(),
                        rtl: &rtl_state,
                        hdl_inputs: &hdl_inputs,
                        connectivity: connectivity.as_deref(),
                        target,
                    }
                    .run(candidates, args.dse_jobs)
                })?;
                (plan, Some(winner))
            } else {
                let plan = plan_with_stream_widths(state, &options, &inputs, &widths)
                    .map_err(|e| CliError::Floorplan(e.to_string()))?;
                (plan, None)
            };
            let xdc = render_xdc(&result, rtl_state.data_design())?;

            let rtl = stage_rtl_tree(&ctx.work_dir, &rtl_state, &hdl_inputs, Some(&result))?;
            Ok((result, implemented, xdc, rtl, connectivity))
        })?;
    state.floorplan = Some(result);
    publish_floorplan_after_update(&ctx.work_dir, &xdc, connectivity.as_deref(), || {
        // Even a first floorplan must require the XDC marker before we
        // replace RTL. A failed directory swap must leave pack disabled.
        work_io::store(&ctx.work_dir, &state)?;
        rtl.publish()?;
        if let Some(winner) = &implemented {
            winner.publish_artifacts(&ctx.work_dir)?;
        }
        Ok(())
    })?;
    if let Some(winner) = implemented {
        winner.log_selection(&ctx.work_dir);
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tapa_ir::{AxiChannelWidths, AxiEndpoint, MemoryBank};

    use crate::testutil::{ctx_at, state_from_json};

    /// The default flag surface every `run` test starts from.
    pub(super) fn test_args() -> FloorplanArgs {
        FloorplanArgs::try_parse_from(["floorplan", "--max-seconds", "60"]).unwrap()
    }

    pub fn synthed_vadd_state() -> WorkState {
        let mut state = state_from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "VecAdd", "target": "xilinx-vitis",
                "tasks": {
                    "VecAdd": {
                        "readable_name": "VecAdd", "srcs": ["VecAdd.cpp"], "include_dirs": [], "defines": [], "level": "upper", "synth": "hls",
                        "ports": [],
                        "tasks": {
                            "A": [{"args": {"out": {"arg": "fifo", "cat": "ostream"}}, "step": 0}],
                            "B": [{"args": {"in": {"arg": "fifo", "cat": "istream"}}, "step": 0}]
                        },
                        "fifos": {"fifo": {"depth": 2, "consumed_by": ["B", 0], "produced_by": ["A", 0]}}
                    },
                    "A": {"readable_name": "A", "srcs": ["A.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                        "ports": [{"cat": "ostream", "name": "out", "type": "float", "width": 32}],
                        "self_area": {"lut": 100, "ff": 200}},
                    "B": {"readable_name": "B", "srcs": ["B.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                        "ports": [{"cat": "istream", "name": "in", "type": "float", "width": 32}],
                        "self_area": {"lut": 50, "ff": 60}}
                }
            }"#,
        );
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".to_string());
        state.flow.synthed = true;
        state
    }

    /// A synthesized direct-M-AXI state: top `Top` forwards `mem` to `Reader`.
    pub fn synthed_direct_mmap_state() -> WorkState {
        let mut state = state_from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "Top", "target": "xilinx-vitis",
                "tasks": {
                    "Top": {
                        "readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "upper", "synth": "hls",
                        "ports": [{"cat":"mmap","name":"mem","type":"int*","width":32}],
                        "tasks": {"Reader": [{"args":{"data":{"arg":"mem","cat":"mmap"}}}]},
                        "fifos": {}
                    },
                    "Reader": {
                        "readable_name": "Reader", "srcs": ["Reader.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                        "ports": [{"cat":"mmap","name":"data","type":"int*","width":32}],
                        "self_area": {"lut":10,"ff":20}
                    }
                }
            }"#,
        );
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".to_string());
        state.flow.platform = Some("xilinx_u280_gen3x16_xdma_1_202211_1".to_string());
        state.flow.synthed = true;
        state
    }

    /// Write a fake HLS Verilog module under `hls/<task>/verilog/<task>.v`.
    pub fn write_hls_module(work_dir: &Path, task: &str, src: &str) {
        let dir = work_dir.join("hls").join(task).join("verilog");
        fs_err::create_dir_all(&dir).expect("hls dir");
        fs_err::write(dir.join(format!("{task}.v")), src).expect("hls verilog");
    }

    fn direct_mmap_interface(
        instance: &str,
        child_port: &str,
        top_port: &str,
    ) -> DirectMmapInterface {
        DirectMmapInterface {
            endpoint: AxiEndpoint {
                instance: instance.to_string(),
                port: child_port.to_string(),
                top_port: top_port.to_string(),
            },
            data_width: 32,
            addr_width: 64,
            id_width: 1,
            channel_widths: AxiChannelWidths {
                read_address: 80,
                read_data: 38,
                write_address: 80,
                write_data: 39,
                write_response: 5,
            },
            bridge_instance: None,
        }
    }

    fn plan_memory(
        interfaces: Vec<DirectMmapInterface>,
        assignment: &str,
    ) -> Result<Vec<MemoryInterface>> {
        let text = format!("[connectivity]\nsp={assignment}\n");
        let bindings = parse_vitis_config(&text).expect("parse connectivity");
        memory_plan_inputs("Top", interfaces, &bindings)
    }

    #[test]
    fn exact_connectivity_becomes_transient_memory_input() {
        let interfaces = [direct_mmap_interface("Reader_0", "data", "input")];
        let inputs = plan_memory(interfaces.to_vec(), "Top.input:HBM[7]").expect("inputs");
        assert_eq!(
            inputs,
            vec![MemoryInterface {
                endpoint: interfaces[0].endpoint.clone(),
                bank: MemoryBank::Hbm { index: 7 },
                channel_widths: interfaces[0].channel_widths,
                bridge_instance: None,
            }]
        );
    }

    #[test]
    fn slash_floorplans_use_packaged_names_in_declaration_order() {
        let dir = tempfile::tempdir().unwrap();
        let rtl = dir.path().join("rtl");
        fs_err::create_dir(&rtl).unwrap();
        fs_err::write(
            rtl.join("Top.v"),
            "module Top(input [31:0] m_axi_mem_RDATA, m_axi_MEM_RDATA, m_axi_MEM_tapa_RDATA);
             wire m_axi_MEM_tapa_tapa_ARVALID; endmodule",
        )
        .unwrap();
        let mut design = synthed_direct_mmap_state().graph;
        let ports = &mut design.tasks.get_mut("Top").unwrap().ports;
        for name in ["MEM", "MEM_tapa"] {
            ports.push(crate::testutil::port(
                name,
                tapa_ir::ArgCategory::Mmap,
                "int*",
                32,
            ));
        }
        let platform = tapa_xilinx::find_slash_platform("slash_v80_service").unwrap();
        let interfaces =
            ["MEM_tapa", "MEM", "mem"].map(|name| direct_mmap_interface("Reader_0", name, name));
        let cfg = dir.path().join("top.cfg");
        // The real MEM_tapa and an internal wire reserve the two shorter aliases.
        for name in ["MEM_tapa_tapa_tapa", "MEM"] {
            let text = format!("[connectivity]\nnk=Top:1:k\nsp=k.m_axi_mem:HBM0\nsp=k.m_axi_{name}:HBM1\nsp=k.m_axi_MEM_tapa:HBM2\n");
            fs_err::write(&cfg, &text).unwrap();
            let (memory, staged) = read_connectivity(
                Some(&cfg),
                "Top",
                interfaces.to_vec(),
                Some((platform, dir.path(), &design)),
            )
            .unwrap();
            assert_eq!(staged.unwrap(), text.as_bytes());
            assert!(memory
                .iter()
                .map(|port| port.bank)
                .eq([2, 1, 0].map(|index| MemoryBank::Hbm { index })));
        }
    }

    #[test]
    fn direct_mmap_requires_connectivity() {
        let interfaces = vec![direct_mmap_interface("Reader_0", "data", "input")];

        let error = read_connectivity(None, "Top", interfaces, None).expect_err("missing input");

        assert!(matches!(error, CliError::InvalidArg(ref message)
            if message.contains("--connectivity") && message.contains("sp=Top.input:<bank>")));
    }

    #[test]
    fn connectivity_must_cover_every_direct_mmap() {
        let interfaces = vec![
            direct_mmap_interface("Reader_0", "data", "input"),
            direct_mmap_interface("Writer_0", "data", "output"),
        ];
        let error =
            plan_memory(interfaces, "Top.input:HBM[0]").expect_err("missing output binding");

        assert!(matches!(error, CliError::InvalidArg(ref message)
            if message.contains("sp=Top.output:<bank>") && message.contains("Writer_0.data")));
    }

    #[test]
    fn connectivity_rejects_unknown_kernel_or_port() {
        let interfaces = [direct_mmap_interface("Reader_0", "data", "input")];
        for endpoint in ["Other.input", "Top.unknown"] {
            let error = plan_memory(interfaces.to_vec(), &format!("{endpoint}:HBM[0]"))
                .expect_err("unknown binding");

            assert!(matches!(error, CliError::InvalidArg(ref message)
                if message.contains(endpoint) && message.contains("kernel `Top`")));
        }
    }

    #[test]
    fn no_memory_design_rejects_stray_sp_binding() {
        let error = plan_memory(Vec::new(), "Top.input:HBM[0]").expect_err("stray binding");
        assert!(matches!(error, CliError::InvalidArg(ref message)
            if message.contains("Top.input") && message.contains("direct M-AXI")));
    }

    #[test]
    fn floorplan_args_reject_unsafe_solver_limits() {
        for value in ["0", "-0.1", "1.01", "NaN", "inf"] {
            FloorplanArgs::try_parse_from(["floorplan", "--usage-limit", value])
                .expect_err("invalid usage limit");
        }
        FloorplanArgs::try_parse_from(["floorplan", "--max-seconds", "0"])
            .expect_err("zero-second solve");
    }

    #[test]
    fn floorplan_args_accept_partition_strategies() {
        for (value, expected) in [
            ("auto", PartitionMode::Auto),
            ("flat", PartitionMode::Flat),
            ("multi-level", PartitionMode::MultiLevel),
        ] {
            let args = FloorplanArgs::try_parse_from(["floorplan", "--partition-strategy", value])
                .expect("valid partition strategy");
            assert_eq!(args.partition_strategy, expected);
        }
    }

    #[test]
    fn floorplan_args_accept_connectivity_file() {
        let args =
            FloorplanArgs::try_parse_from(["floorplan", "--connectivity", "configs/link.ini"])
                .expect("connectivity argument");
        assert_eq!(args.connectivity, Some(PathBuf::from("configs/link.ini")));
    }

    #[test]
    fn floorplan_args_validate_minimal_dse_surface() {
        let args =
            FloorplanArgs::try_parse_from(["floorplan", "--dse"]).expect("DSE defaults must parse");
        assert!(args.dse);
        assert!((args.dse_min - 0.55).abs() < f64::EPSILON);
        assert!((args.dse_max - 0.90).abs() < f64::EPSILON);
        assert!((args.dse_step - 0.03).abs() < f64::EPSILON);
        assert_eq!(args.dse_jobs, 1);

        for argv in [
            vec!["floorplan", "--dse", "--dse-jobs", "0"],
            vec!["floorplan", "--dse-min", "0.5"],
            vec!["floorplan", "--dse", "--usage-limit", "0.7"],
        ] {
            FloorplanArgs::try_parse_from(argv).expect_err("invalid DSE arguments");
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let invalid_range = FloorplanArgs::try_parse_from([
            "floorplan",
            "--dse",
            "--dse-min",
            "0.9",
            "--dse-max",
            "0.5",
        ])
        .expect("individual limits parse");
        let error = run(&invalid_range, &ctx_at(dir.path()))
            .expect_err("DSE range must be validated before work-dir I/O");
        assert!(matches!(error, CliError::InvalidArg(_)));
    }

    #[test]
    fn direct_floorplan_run_validates_options_before_io() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = run(
            &FloorplanArgs {
                usage_limit: 0.0,
                ..test_args()
            },
            &ctx_at(dir.path()),
        )
        .expect_err("invalid usage limit");
        assert!(matches!(err, CliError::InvalidArg(_)));
    }

    #[test]
    fn failed_floorplan_update_leaves_outputs_inactive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let active_path = dir.path().join(FLOORPLAN_XDC);
        let connectivity_path = dir.path().join(FLOORPLAN_CONNECTIVITY);
        fs_err::write(&active_path, "old constraints").expect("old xdc");
        fs_err::write(&connectivity_path, "old connectivity").expect("old connectivity");

        let err = publish_floorplan_after_update(
            dir.path(),
            "new constraints",
            Some(b"new connectivity"),
            || {
                Err(CliError::Codegen(
                    "injected regeneration failure".to_string(),
                ))
            },
        )
        .expect_err("update must fail");

        assert!(
            matches!(err, CliError::Codegen(ref message) if message == "injected regeneration failure"),
            "the original failure must be preserved: {err}",
        );
        assert!(
            !active_path.exists(),
            "a failed update must not leave an XDC marker for pack",
        );
        assert!(
            !connectivity_path.exists(),
            "a failed update must not leave staged connectivity active",
        );
    }

    #[test]
    fn connectivity_is_syntax_checked_and_kept_byte_for_byte() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_path = dir.path().join("input.ini");
        let bytes = b"[connectivity]\r\n# keep this spelling\r\nsp=Top.mem:HBM[3]\r\n";
        fs_err::write(&source_path, bytes).expect("write connectivity");

        let interfaces = vec![direct_mmap_interface("Reader_0", "data", "mem")];
        let (memory, connectivity) = read_connectivity(Some(&source_path), "Top", interfaces, None)
            .expect("read connectivity");
        assert_eq!(memory.len(), 1);
        publish_floorplan_after_update(dir.path(), "constraints", connectivity.as_deref(), || {
            Ok(())
        })
        .expect("publish");

        assert_eq!(
            fs_err::read(dir.path().join(FLOORPLAN_CONNECTIVITY)).expect("read staged"),
            bytes,
            "the link step must receive the exact configuration that was parsed",
        );
        assert!(dir.path().join(FLOORPLAN_XDC).is_file());
    }

    #[test]
    fn malformed_connectivity_is_rejected_before_publication() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_path = dir.path().join("bad.ini");
        fs_err::write(&source_path, "[connectivity]\nsp=Top.mem:HBM[x]\n")
            .expect("write connectivity");

        let interfaces = vec![direct_mmap_interface("Reader_0", "data", "mem")];
        let error = read_connectivity(Some(&source_path), "Top", interfaces, None)
            .expect_err("syntax must fail");
        assert!(matches!(error, CliError::InvalidArg(ref message)
            if message.contains("invalid connectivity file") && message.contains("HBM[x]")));
        assert!(!dir.path().join(FLOORPLAN_CONNECTIVITY).exists());
        assert!(!dir.path().join(FLOORPLAN_XDC).exists());
    }

    #[test]
    fn direct_m_axi_errors_are_reported_before_solver_launch() {
        for (connectivity, expected) in [
            (None, "--connectivity"),
            (Some("sp=Other.mem:HBM[0]"), "Other.mem"),
            (Some("sp=Top.mem:HBM[32]"), "maps to 0 device slots"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            work_io::store(dir.path(), &synthed_direct_mmap_state()).expect("store");
            write_hls_module(
                dir.path(),
                "Top",
                "module Top(input wire ap_clk, input wire ap_rst_n); endmodule",
            );
            write_direct_mmap_hls_module(dir.path());
            let connectivity_path = connectivity.map(|binding| {
                let path = dir.path().join("connectivity.ini");
                fs_err::write(&path, format!("[connectivity]\n{binding}\n"))
                    .expect("write connectivity");
                path
            });
            let error = run(
                &FloorplanArgs {
                    connectivity: connectivity_path,
                    ..test_args()
                },
                &ctx_at(dir.path()),
            )
            .expect_err("invalid memory input must fail before CBC");

            assert!(error.to_string().contains(expected), "got {error}");
            assert!(!dir.path().join(FLOORPLAN_XDC).exists());
        }
    }

    fn run_vadd(work: &Path, state: &WorkState) -> Option<Result<()>> {
        work_io::store(work, state).expect("store");
        for (name, task) in &state.graph.tasks {
            if task.synth != tapa_ir::SynthTarget::Hls {
                continue;
            }
            let pins = match name.as_str() {
                "A" => ", output wire [31:0] out_din, output wire out_write, input wire out_full_n",
                "B" => ", input wire [31:0] in_dout, input wire in_empty_n, output wire in_read",
                _ => "",
            };
            write_hls_module(
                work,
                name,
                &format!("module {name}(input wire ap_clk, input wire ap_rst_n{pins}); endmodule"),
            );
        }
        match run(&test_args(), &ctx_at(work)) {
            Err(CliError::Floorplan(msg)) if msg.contains("failed to run the solver") => {
                eprintln!("skipping floorplan: cbc not available ({msg})");
                None
            }
            result => Some(result),
        }
    }

    fn floorplan_vadd(work: &Path, state: &WorkState) -> Option<tapa_ir::FloorplanResult> {
        run_vadd(work, state)?.expect("floorplan");
        let mut saved = work_io::load(work).expect("reload");
        let floorplan = saved.floorplan.take().expect("floorplan stored");
        assert_eq!(&saved, state, "floorplanning must retain the source design");
        Some(floorplan)
    }

    #[test]
    fn interrupted_first_floorplan_cannot_package_new_rtl_with_old_state() {
        use crate::steps::pack::{self, PackArgs};

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let mut state = synthed_vadd_state();
        state.graph.target = tapa_ir::Target::XilinxHls;
        // Replacing the second tree fails after the first has landed.
        fs_err::write(work.join("template"), "keep").unwrap();
        let Some(result) = run_vadd(work, &state) else {
            return;
        };
        result.expect_err("a regular file cannot be replaced as a directory");
        assert!(work.join("rtl/VecAdd.v").is_file());
        assert_eq!(
            fs_err::read_to_string(work.join("template")).unwrap(),
            "keep"
        );
        let args = PackArgs {
            output: Some(work.join("design.zip")),
            custom_rtl: vec![],
        };
        let err = pack::run(&args, &ctx_at(work)).expect_err("partial floorplan");
        assert!(
            matches!(err, CliError::MissingState { path, .. } if path == work.join(FLOORPLAN_XDC))
        );
    }

    #[test]
    fn floorplan_step_writes_xdc_and_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = synthed_vadd_state();
        let mut group = state.graph.tasks["VecAdd"].clone();
        group.srcs = vec!["Group.cpp".to_string()];
        group.readable_name = "Group".to_string();
        let top = state.graph.tasks.get_mut("VecAdd").expect("top");
        top.tasks = BTreeMap::from([(
            "Group".to_string(),
            vec![tapa_ir::TaskInstance {
                name: None,
                args: BTreeMap::new(),
                step: -1,
                position: 0,
            }],
        )]);
        top.fifos.clear();
        state.graph.tasks.insert("Group".to_string(), group);
        let Some(floorplan) = floorplan_vadd(dir.path(), &state) else {
            return;
        };
        let xdc = fs_err::read_to_string(dir.path().join(FLOORPLAN_XDC)).expect("xdc");
        assert!(xdc.contains("create_pblock SLOT_X"), "xdc has pblocks");
        assert_eq!(floorplan.device, "u280");
        for controller in [
            tapa_ir::global_controller_instance_name().to_string(),
            tapa_ir::local_controller_instance_name("A_0"),
            tapa_ir::local_controller_instance_name("B_0"),
            tapa_ir::local_controller_instance_name("Group_0_VecAdd"),
            tapa_ir::scope_controller_instance_name("Group_0_VecAdd"),
        ] {
            assert!(
                floorplan.regions.contains_key(&controller),
                "missing planned controller {controller}",
            );
        }
        assert_eq!(
            floorplan.regions.len(),
            8,
            "two leaves, the FIFO, and five controller instances",
        );
    }

    pub(super) fn mixed_vadd_state() -> WorkState {
        let mut state = synthed_vadd_state();
        state.flow.part_num = Some("xcvc1902-vsva2197-2MP-e-S".into());
        state.flow.clock_period = Some(tapa_ir::ClockPeriod::from_picoseconds(3330));
        state.graph.tasks.get_mut("B").unwrap().synth = tapa_ir::SynthTarget::Aie;
        let top = state.graph.tasks.get_mut("VecAdd").unwrap();
        top.ports.push(crate::testutil::port(
            "n",
            tapa_ir::ArgCategory::Scalar,
            "int",
            32,
        ));

        state
    }

    #[test]
    fn floorplan_keeps_plios_and_places_only_pl_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = mixed_vadd_state();
        state.flow.skip_aie = true;
        let Some(plan) = floorplan_vadd(dir.path(), &state) else {
            return;
        };
        assert!(plan.regions.contains_key("A_0"));
        assert!(!plan.regions.contains_key("B_0"));
        let rtl = fs_err::read_to_string(dir.path().join("rtl/VecAdd.v")).unwrap();
        assert!(rtl.contains("fifo_TDATA"));
        assert!(!rtl.contains("B B_0"));
    }

    fn write_direct_mmap_hls_module(work_dir: &std::path::Path) {
        let parsed = tapa_rtl::VerilogModule::parse(
            "module Reader(input wire ap_clk, input wire ap_rst_n); endmodule",
        )
        .expect("parse Reader");
        let mut module = tapa_rtl::mutation::MutableModule::from_parsed(parsed);
        tapa_codegen::m_axi::add_m_axi_ports_with_id_width(&mut module, "data", 32, 64, 1).unwrap();
        write_hls_module(work_dir, "Reader", &module.emit().unwrap());
    }

    #[test]
    fn floorplan_step_regenerates_head_body_tail_rtl() {
        // A and B are too large to share a u280 slot, so the stream between
        // them crosses a boundary and must use the floorplanned handshake
        // pipeline in the regenerated top RTL.
        let mut state = synthed_vadd_state();
        for task in ["A", "B"] {
            state.graph.tasks.get_mut(task).unwrap().self_area = Some(tapa_ir::Area {
                lut: 120_000,
                ..tapa_ir::Area::default()
            });
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let work_dir = dir.path();
        let Some(floorplan) = floorplan_vadd(work_dir, &state) else {
            return;
        };
        let top_v = fs_err::read_to_string(work_dir.join("rtl").join("VecAdd.v")).expect("top rtl");
        assert!(top_v.contains("tapa_hs_pipeline"), "got:\n{top_v}");
        let xdc = fs_err::read_to_string(work_dir.join(FLOORPLAN_XDC)).expect("xdc");
        for controller in [
            "__tapa_global_controller",
            "__tapa_local_controller_A_0",
            "__tapa_local_controller_B_0",
        ] {
            assert!(top_v.contains(controller), "missing {controller}:\n{top_v}");
            assert!(xdc.contains(controller), "missing {controller}:\n{xdc}");
        }
        assert!(
            top_v.contains("__tapa_control_A_0_launch")
                || top_v.contains("__tapa_control_B_0_launch"),
            "cross-slot Launch pipeline missing:\n{top_v}",
        );
        assert!(work_dir.join("rtl").join("tapa_control.v").is_file());

        for hierarchy in ["TAPA_HS_HEAD", "TAPA_HS_BODY", "TAPA_HS_TAIL"] {
            assert!(xdc.contains(hierarchy), "missing {hierarchy}:\n{xdc}");
        }

        assert!(floorplan
            .regions
            .contains_key(tapa_ir::global_controller_instance_name()));
        assert!(
            floorplan
                .routes
                .iter()
                .any(|route| matches!(route.channel, tapa_ir::RoutedChannel::Control { .. })),
            "the forced crossing must publish typed control routes",
        );
    }

    #[test]
    fn floorplan_charges_storage_at_the_generated_fifo_width() {
        // HLS packed the 64-bit object into the fixture's 32-bit FIFO
        // data port (including EoT). At depth 4096 the declared width
        // would select URAM while the generated FIFO uses block RAM.
        let mut state = synthed_vadd_state();
        for task in ["A", "B"] {
            state.graph.tasks.get_mut(task).unwrap().ports[0].width = 64;
        }
        let top = state.graph.tasks.get_mut("VecAdd").unwrap();
        top.fifos.get_mut("fifo").unwrap().depth = Some(4096);
        let dir = tempfile::tempdir().expect("tempdir");
        let Some(plan) = floorplan_vadd(dir.path(), &state) else {
            return;
        };
        assert!(plan.slot_usage.values().any(|area| area.bram_18k > 0));
        assert!(plan.slot_usage.values().all(|area| area.uram == 0));
    }

    #[test]
    fn floorplan_before_synth_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = synthed_vadd_state();
        state.flow.synthed = false;
        work_io::store(dir.path(), &state).expect("store");
        let error = run(&test_args(), &ctx_at(dir.path())).expect_err("must require synth");
        assert!(matches!(
            error,
            CliError::Floorplan(ref message)
                if message == "run `synth` before `floorplan`: the placement needs per-task areas"
        ));
    }
}
