//! `run_native` orchestrator for `tapa synth`.
//!
//! The AIE-only branch returns after its graph build and optional report
//! refresh. Otherwise this threads device resolution → state persistence →
//! manifest staging → HLS runs → RTL codegen → final state persistence. Also
//! owns the unsupported-flag gating and the HLS cflag construction; the
//! recursive Verilog-file walker feeding codegen lives in `hls_run`.

use tapa_ir::{ClockPeriod, Graph, Task, WorkState};
use tapa_xilinx::{CsynthReport, DeviceInfo, ToolRunner};

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work as work_io;
use crate::tapacc::cflags::{get_remote_hls_cflags, get_tapacc_cflags};
use crate::tapacc::discover::{find_resource, Resource};

use super::device_resolve::resolve_device_info;
use super::hls_run::{run_hls_for_tasks, HlsReuse, HlsRunOptions};
use super::hls_sources::stage_hls_sources;
use super::post_synth_util::emit_post_synth_util;
use super::report::{build_aie_section, write_top_report, AieSection};
use super::rtl_codegen::{generate_rtl_tree, write_templates_info, TaskHdlInputs};
use super::SynthArgs;

/// Validate the flag surface, resolve the device, persist settings,
/// then drive manifest staging → HLS for every HLS-targeted task (upper
/// shells included) → RTL codegen.
pub(super) fn run_native(
    args: &SynthArgs,
    ctx: &CliContext,
    runner: &dyn ToolRunner,
    mut state: WorkState,
) -> Result<WorkState> {
    let (mut partition, mut projected) = synth_partition(args, &state.graph)?;
    state.host_tasks = match &partition {
        Some(partition) => partition.host_tasks(&state.graph)?,
        None => Vec::new(),
    };
    let device = resolve_device_info(args, state.graph.target)?;
    if args.aie_place {
        let p = partition.as_mut().ok_or_else(|| {
            CliError::InvalidArg("`--aie-place` requires an AI Engine task".into())
        })?;
        tapa_floorplan::aie::place(p, &device.part_num)?;
    }
    let clock_period = device.clock_period;
    // Persist invalidation before either build. A graph-only rebuild may
    // reuse PL results only for the exact same device and requested clock.
    if !args.aie_only
        || state.flow.part_num.as_deref() != Some(device.part_num.as_str())
        || state.flow.platform != args.platform
        || state.flow.clock_period != Some(clock_period)
    {
        state.flow.synthed = false;
        state.floorplan = None;
    }
    state.flow.part_num = Some(device.part_num.clone());
    state.flow.platform.clone_from(&args.platform);
    state.flow.clock_period = Some(clock_period);
    // Keep the previous skip policy until an AIE-only rebuild succeeds.
    if !args.aie_only {
        state.flow.skip_aie = args.skip_aie;
    }
    work_io::store(&ctx.work_dir, &state)?;

    let build = partition
        .as_ref()
        .filter(|_| !args.skip_aie || args.aie_only);
    let graph_dir = crate::aie::dir(&ctx.work_dir, "hw");
    if build.is_none() && graph_dir.exists() {
        // A graph left from an earlier run must not be packed with this one.
        fs_err::remove_dir_all(&graph_dir)?;
    }
    let kernel = projected.as_ref().unwrap_or(&state.graph);
    let aie_report = build
        .map(|p| build_aie(args, ctx, runner, &state.graph, kernel, p, clock_period))
        .transpose()?;
    let report = |kernel: &Graph| {
        write_top_report(
            &ctx.work_dir,
            kernel,
            &args.override_report_schema_version,
            aie_report.as_ref(),
        )
    };
    if args.aie_only {
        state.flow.skip_aie = false;
        work_io::store(&ctx.work_dir, &state)?;
        if state.flow.synthed
            && ["report.json", "report.yaml"]
                .iter()
                .any(|file| ctx.work_dir.join(file).exists())
        {
            report(kernel)?;
            log::info!("refreshed the root report with the new AI Engine mapping");
        }
        return Ok(state);
    }
    let has_pl = partition.is_none() || projected.is_some();
    if has_pl {
        let flatten = state.flow.flatten_hierarchy;
        let build = |kernel| build_pl(args, ctx, runner, kernel, device, flatten);
        if let Some(kernel) = projected {
            projected = Some(build(kernel)?);
        } else {
            state.graph = build(state.graph)?;
        }
    }
    let kernel = projected.as_ref().unwrap_or(&state.graph);
    report(kernel)?;
    if has_pl {
        write_templates_info(&ctx.work_dir, kernel)?;
    }
    if let Some(projected) = &projected {
        // Persist measurements, never the physical projection.
        for (name, task) in &projected.tasks {
            if let Some(original) = state.graph.tasks.get_mut(name) {
                original.clock_period = task.clock_period;
                original.self_area = task.self_area;
                original.total_area = task.total_area;
            }
        }
    }
    state.flow.synthed = true;
    work_io::store(&ctx.work_dir, &state)?;
    if has_pl {
        report_timing_summary(clock_period, projected.as_ref().unwrap_or(&state.graph));
    }
    Ok(state)
}

fn synth_partition(
    args: &SynthArgs,
    graph: &Graph,
) -> Result<(Option<tapa_ir::AiePartition>, Option<Graph>)> {
    let top_frames = crate::aie::top_frames(args.platform.as_deref());
    let (partition, projected) = tapa_ir::AiePartition::split(graph, top_frames)?;
    if args.aie_only && partition.is_none() {
        return Err(CliError::InvalidArg(
            "`--aie-only` requires an AI Engine partition, but the design has no AI Engine task"
                .to_string(),
        ));
    }
    if partition.is_some() && graph.target != tapa_ir::Target::XilinxVitis {
        return Err(CliError::InvalidArg(
            "AI Engine tasks are linked by `v++`; analyze with `--target xilinx-vitis`".to_string(),
        ));
    }
    if let Some(partition) = &partition {
        crate::aie::warn_narrow_boundaries(partition);
        if projected.is_none() && args.skip_aie {
            return Err(CliError::InvalidArg(
                "`--skip-aie` builds the PL half, but the top runs on the AI Engine and the \
                 design has none"
                    .into(),
            ));
        }
    }
    Ok((partition, projected))
}

/// HLS, RTL and optional utilization operate on the same physical graph.
fn build_pl(
    args: &SynthArgs,
    ctx: &CliContext,
    runner: &dyn ToolRunner,
    mut pl_graph: Graph,
    device: DeviceInfo,
    flatten_hierarchy: bool,
) -> Result<Graph> {
    let sources = stage_hls_sources(&ctx.work_dir, &pl_graph)?;

    let opts = HlsRunOptions {
        part_num: device.part_num,
        clock_period: device.clock_period,
        other_configs: args.other_hls_configs.clone(),
        cflags: build_hls_cflags(ctx.remote_config.is_some()),
        reuse: if args.hls_fixtures {
            HlsReuse::Fixtures
        } else if args.require_hls_cache {
            HlsReuse::Required
        } else if args.skip_hls_based_on_mtime {
            HlsReuse::IfFresh
        } else {
            HlsReuse::Never
        },
        jobs: args.jobs,
        keep_work_dir: args.keep_hls_work_dir,
    };
    let hls_results = run_hls_for_tasks(runner, &ctx.work_dir, &pl_graph, &sources, &opts)?;

    let mut hdl_inputs: TaskHdlInputs = TaskHdlInputs::new();
    for (task_name, out) in hls_results {
        if let Some(task) = pl_graph.tasks.get_mut(&task_name) {
            apply_hls_metrics(&task_name, task, &out.csynth)?;
        }
        hdl_inputs.insert(task_name, out.verilog_files);
    }
    let projection = flatten_hierarchy
        .then(|| tapa_ir::transforms::flatten_with_origins(&pl_graph))
        .transpose()
        .map_err(|error| CliError::Codegen(format!("cannot flatten the task graph: {error}")))?;
    let (mut design, emission) =
        generate_rtl_tree(&ctx.work_dir, pl_graph, &hdl_inputs, projection)?;

    // Per-task OOC Vivado synth → hierarchical utilization → `total_area`.
    // When disabled (the default), the report derives effective totals
    // recursively from the HLS-populated `self_area` maps.
    if args.enable_synth_util {
        emit_post_synth_util(
            &ctx.work_dir,
            &mut design,
            &opts.part_num,
            args.jobs,
            runner,
            &sources,
            emission.as_ref(),
        )?;
    }
    Ok(design)
}

/// Compile the AI Engine partition for hardware into
/// `<work_dir>/aie/hw/libadf.a`, with its PLIOs at the PL clock.
fn build_aie(
    args: &SynthArgs,
    ctx: &CliContext,
    runner: &dyn ToolRunner,
    graph: &Graph,
    kernel: &Graph,
    partition: &tapa_ir::AiePartition,
    clock_period: ClockPeriod,
) -> Result<AieSection> {
    use crate::aie::{device, dir, prepare, GraphBuild};
    let (job, _) = prepare(
        &ctx.work_dir,
        graph,
        partition,
        &crate::aie::kernel_args(kernel)?,
        GraphBuild {
            dir: dir(&ctx.work_dir, "hw"),
            target: tapa_xilinx::tools::aie::AieTarget::Hw,
            device: device(args.platform.as_deref(), args.part_num.as_deref())?,
            pl_freq_mhz: Some(1000.0 / clock_period.nanoseconds()),
            pl_control: tapa_xilinx::tools::aie::pl_control::required(
                args.platform.as_deref().unwrap_or_default(),
            ),
            sim: None,
        },
    )?;
    log::info!(
        "compiling {} AI Engine kernel(s) into {}",
        partition.kernels.len(),
        job.graph_dir.join("libadf.a")
    );
    let (mapping, archive) = tapa_xilinx::tools::aie::synthesize(runner, &job, partition)?;
    // A graph-only build can leave reusable PL results without writing
    // a top report. Validate the interface before pack can see the graph.
    let section = build_aie_section(mapping, partition, job.pl_control)?;
    fs_err::rename(archive, job.graph_dir.join("libadf.a"))?;
    Ok(section)
}

/// Say whether HLS met the requested clock period, and if not, which task
/// was worst.
fn report_timing_summary(target: ClockPeriod, graph: &tapa_ir::TaskGraph) {
    let Some((worst_task, worst)) = graph
        .tasks
        .iter()
        .filter_map(|(name, task)| task.clock_period.map(|period| (name, period)))
        .max_by_key(|(_, period)| period.picoseconds())
    else {
        return;
    };
    let target_ns = target.nanoseconds();
    let worst_ns = worst.nanoseconds();
    if worst > target {
        log::warn!(
            "HLS estimates {worst_ns:.3} ns ({:.1} MHz) for the critical task `{worst_task}`, \
             over the {target_ns:.3} ns ({:.1} MHz) target; see report.json for the per-task breakdown",
            1000.0 / worst_ns,
            1000.0 / target_ns,
        );
    } else {
        log::info!(
            "HLS estimates {worst_ns:.3} ns ({:.1} MHz) for the critical task `{worst_task}`, \
             within the {target_ns:.3} ns target",
            1000.0 / worst_ns,
        );
    }
}

/// Apply the raw metrics reported by HLS to a task.
///
/// `clock_period` stores the achieved estimate, not the requested target.
/// `total_area` is cleared because it is either re-populated by optional
/// out-of-context synthesis or derived recursively from `self_area` by the
/// report emitter.
fn apply_hls_metrics(task_name: &str, task: &mut Task, report: &CsynthReport) -> Result<()> {
    task.clock_period = Some(
        ClockPeriod::from_nanoseconds_str(&report.estimated_clock_period_ns).map_err(|error| {
            CliError::Report(format!(
                "HLS reported an unusable clock period for `{task_name}`: {error}"
            ))
        })?,
    );
    task.self_area = Some(report.area);
    // Cleared because it is either re-populated by optional out-of-context
    // synthesis or derived recursively from `self_area`.
    task.total_area = None;
    Ok(())
}

/// Build the shared HLS cflags TAIL: vendor/tapa include resolution
/// (`get_tapacc_cflags()`, so `-isystem <tapa-lib>` etc. are forwarded
/// into HLS) followed by the `-DTAPA_TARGET_*` defines and a
/// `-I <tapa-extra-runtime-include>` entry when the resource can be
/// resolved ("WORKAROUND: Vitis HLS requires -I or gflags cannot be
/// found..." branch).
///
/// The user's graph cflags and the per-task manifest flags are
/// prepended by [`task_cflags`](super::hls_run) — which also means the
/// `-I <tapa-extra-runtime-include>` workaround flag must stay the
/// LAST element this returns: Vitis 2025.2's unified (vitis-run) flow
/// glues any `-cflags` token ending in the exact string `include` to
/// the token after it (clang `-include <file>` argument-merging
/// semantics), destroying both. The directory name ends in `include`
/// by construction, so nothing load-bearing may follow it.
fn build_hls_cflags(remote: bool) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    // Remote HLS substitutes `get_tapacc_cflags()` (local
    // vendor/stdlib paths) with `get_remote_hls_cflags()` when
    // `~/.taparc` is active — the
    // remote host ships its own vendor headers via `settings64.sh`,
    // and a host-specific macOS `__assert_rtn` remap is added so
    // macOS → Linux remote synth does not mis-expand assert() into
    // `__assert_rtn(func,file,line,expr)`.
    if remote {
        flags.extend(get_remote_hls_cflags());
    } else {
        flags.extend(get_tapacc_cflags());
    }
    flags.push("-DTAPA_TARGET_DEVICE_".to_string());
    flags.push("-DTAPA_TARGET_XILINX_HLS_".to_string());
    // Vitis HLS requires `-I` (not `-isystem`) to locate gflags during build.
    if let Ok(p) = find_resource(Resource::TapaExtraRuntimeInclude) {
        flags.push(format!("-I{}", p.display()));
    }
    flags
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::similar_names,
        reason = "the `args`/`argv` pair appears throughout the dispatcher; \
                  matching the production names keeps tests legible"
    )]

    use super::*;

    use std::path::Path;
    use std::sync::Mutex;

    use clap::Parser;

    use std::collections::BTreeMap;

    use tapa_ir::{Area, ArgCategory, FloorplanResult, SynthTarget, Target, TaskGraph, TaskLevel};
    use tapa_xilinx::tools::aie::report::{AieKernelReport, AieReport, AieTile};
    use tapa_xilinx::{MockToolRunner, ToolInvocation, ToolOutput};

    use crate::steps::synth::fixtures;
    use crate::testutil::ctx_at;

    fn synthesize(
        args: &SynthArgs,
        ctx: &CliContext,
        runner: &dyn ToolRunner,
    ) -> Result<WorkState> {
        run_native(args, ctx, runner, work_io::load(&ctx.work_dir)?)
    }

    fn parse_synth(extra: &[&str]) -> SynthArgs {
        let mut argv = vec!["synth"];
        argv.extend_from_slice(extra);
        SynthArgs::try_parse_from(argv).expect("parse synth args")
    }

    const AIE_PART: &str = "xcvc1902-vsva2197-2MP-e-S";

    fn task(name: &str, level: TaskLevel, synth: SynthTarget) -> Task {
        Task {
            level,
            readable_name: name.to_string(),
            synth,
            ..crate::testutil::task(name)
        }
    }

    /// Smallest valid hybrid graph: one AIE leaf and a scalar PL control
    /// argument. It needs no FIFO fixture to exercise the AIE-only boundary.
    fn aie_work_state() -> WorkState {
        let mut top = task("Top", TaskLevel::Upper, SynthTarget::Hls);
        top.ports
            .push(crate::testutil::port("n", ArgCategory::Scalar, "int", 32));
        top.tasks.insert("Add".to_string(), fixtures::instances(1));
        WorkState::new(TaskGraph {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: Target::XilinxVitis,
            tasks: BTreeMap::from([
                (
                    "Add".to_string(),
                    task("Add", TaskLevel::Lower, SynthTarget::Aie),
                ),
                ("Top".to_string(), top),
            ]),
            cflags: Vec::new(),
        })
    }

    fn prepare_aie_work(work: &Path, state: &WorkState) {
        work_io::store(work, state).expect("store state");
        let rewritten = work.join(crate::tapacc::REWRITTEN_DIR);
        fs_err::create_dir_all(&rewritten).expect("mkdir rewritten");
        fs_err::write(rewritten.join("Add.cpp"), "void Add() {}\n").expect("write AIE source");
    }

    fn aie_only_args(part: &str, clock: &str) -> SynthArgs {
        parse_synth(&["--aie-only", "--part-num", part, "--clock-period", clock])
    }

    fn compiler_report() -> serde_json::Value {
        serde_json::json!({
            "blockTypes": {"kernel": {"type": "function", "function": "tapa_aie_Add_0"}},
            "blockInstances": {"k": {"blockType": "kernel", "fabric": "me"}},
            "mapping": {"blockInstanceMapping": {
                "k": {"coreInfo": {"column": 1, "row": 0}}
            }}
        })
    }

    fn mock_aie_compile(work: &Path, program_bytes: u64) -> MockToolRunner {
        let runner = MockToolRunner::new();
        runner.push_ok(
            "aiecompiler",
            ToolOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        let reports = work.join("aie/hw/Work/reports");
        runner.attach_download(
            crate::util::utf8(work.join("aie/hw/unverified.a")),
            b"compiled graph".to_vec(),
        );
        runner.attach_download(
            crate::util::utf8(reports.join("compiler_report.json")),
            compiler_report().to_string().into_bytes(),
        );
        runner.attach_download(
            crate::util::utf8(work.join("aie/hw/Work/aie/1_0/Release/1_0.map")),
            format!("Memory map for memory 'PM':\n  Width = 8 bits\n  Used = {program_bytes}\n")
                .into_bytes(),
        );
        runner
    }

    fn synthesized_aie_state() -> WorkState {
        let mut state = aie_work_state();
        state.flow.part_num = Some(AIE_PART.to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state.flow.synthed = true;
        state.floorplan = Some(crate::testutil::mock_floorplan_result("vck190", (1, 1)));
        let top = state.graph.tasks.get_mut("Top").expect("top");
        top.clock_period = Some(ClockPeriod::from_picoseconds(2000));
        top.self_area = Some(Area {
            lut: 7,
            ..Area::default()
        });
        state
    }

    fn write_current_report(work: &Path, state: &WorkState, program_bytes: u64) {
        let (partition, projected) =
            tapa_ir::AiePartition::split(&state.graph, tapa_ir::TopFrames::Gmio)
                .expect("kernel graph");
        let partition = partition.expect("AIE partition");
        let kernel = projected.as_ref().unwrap_or(&state.graph);
        let aie = AieReport {
            tiles_used: 1,
            plio_map: BTreeMap::new(),
            per_kernel: BTreeMap::from([(
                "tapa_aie_Add_0".to_string(),
                AieKernelReport {
                    tile: AieTile { column: 1, row: 0 },
                    program_bytes,
                },
            )]),
        };
        let section = build_aie_section(aie, &partition, false).expect("check mapping");
        write_top_report(work, kernel, "", Some(&section)).expect("write report");
    }

    #[test]
    fn aie_only_conflicts_with_skip_aie() {
        let error = SynthArgs::try_parse_from(["synth", "--aie-only", "--skip-aie"])
            .expect_err("conflicting one-sided builds");
        assert!(error.to_string().contains("--skip-aie"), "{error}");
    }

    #[test]
    fn aie_only_rejects_a_design_without_an_aie_partition() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = aie_work_state();
        state.graph.tasks.get_mut("Add").expect("Add").synth = SynthTarget::Hls;
        work_io::store(dir.path(), &state).expect("store state");
        let runner = MockToolRunner::new();

        // No device flags: the missing partition must be reported first.
        let error = synthesize(&parse_synth(&["--aie-only"]), &ctx_at(dir.path()), &runner)
            .expect_err("no AIE partition");

        assert!(error.to_string().contains("no AI Engine task"), "{error}");
        assert!(runner.calls().is_empty(), "no tool may run");
    }

    #[test]
    fn aie_only_runs_no_pl_stage_or_fabricates_a_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let state = aie_work_state();
        prepare_aie_work(work, &state);
        let runner = mock_aie_compile(work, 4096);
        let mut args = aie_only_args(AIE_PART, "3.33");
        args.enable_synth_util = true;

        synthesize(&args, &ctx_at(work), &runner).expect("AIE-only synth");
        assert_eq!(
            fs_err::read(work.join("aie/hw/libadf.a")).expect("published archive"),
            b"compiled graph"
        );

        assert_eq!(
            runner
                .calls()
                .iter()
                .map(|call| call.program.as_str())
                .collect::<Vec<_>>(),
            ["aiecompiler"]
        );
        for artifact in [
            "hls",
            "rtl",
            "templates_info.json",
            "report.json",
            "report.yaml",
        ] {
            assert!(!work.join(artifact).exists(), "unexpected {artifact}");
        }
        let persisted = work_io::load(work).expect("load state");
        assert!(!persisted.flow.synthed, "analyze state is never promoted");
        assert!(!persisted.flow.skip_aie);
        assert_eq!(persisted.flow.part_num.as_deref(), Some(AIE_PART));
        assert_eq!(persisted.graph, state.graph, "PL metrics are untouched");
    }

    #[test]
    fn aie_only_reuses_matching_pl_results_and_refreshes_current_reports() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let mut state = synthesized_aie_state();
        state.flow.skip_aie = true;
        prepare_aie_work(work, &state);
        write_current_report(work, &state, 1);
        let runner = mock_aie_compile(work, 4096);

        synthesize(&aie_only_args(AIE_PART, "3.33"), &ctx_at(work), &runner)
            .expect("AIE-only synth");

        let persisted = work_io::load(work).expect("load state");
        assert!(persisted.flow.synthed);
        assert!(!persisted.flow.skip_aie, "pack expects the new AIE sidecar");
        assert_eq!(persisted.floorplan, state.floorplan);
        assert_eq!(
            persisted.graph, state.graph,
            "typed PL metrics are preserved"
        );
        let report: serde_json::Value = serde_json::from_str(
            &fs_err::read_to_string(work.join("report.json")).expect("read report"),
        )
        .expect("parse report");
        assert_eq!(
            report["aie"]["per_kernel"]["tapa_aie_Add_0"]["program_bytes"],
            4096
        );
        assert_eq!(report["performance"]["clock_period"], "2");
        assert_eq!(report["area"]["total"]["LUT"], 7);
    }

    #[test]
    fn aie_only_refreshes_a_graph_without_a_pl_kernel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let mut state = aie_work_state();
        state.graph.tasks.get_mut("Top").expect("top").synth = SynthTarget::Aie;
        prepare_aie_work(work, &state);
        let args = parse_synth(&["--part-num", AIE_PART, "--clock-period", "3.33"]);
        synthesize(&args, &ctx_at(work), &mock_aie_compile(work, 1)).expect("graph-only synth");

        synthesize(
            &aie_only_args(AIE_PART, "3.33"),
            &ctx_at(work),
            &mock_aie_compile(work, 4096),
        )
        .expect("refresh graph-only synth");
        let report: serde_json::Value =
            serde_json::from_slice(&fs_err::read(work.join("report.json")).expect("read report"))
                .expect("parse report");
        assert_eq!(
            report["aie"]["per_kernel"]["tapa_aie_Add_0"]["program_bytes"],
            4096
        );
        assert!(!work.join("rtl").exists());
    }

    #[test]
    fn aie_only_changed_part_or_clock_invalidates_pl_results() {
        for (part, clock) in [("xcvc1902-changed", "3.33"), (AIE_PART, "4.0")] {
            let dir = tempfile::tempdir().expect("tempdir");
            let work = dir.path();
            let state = synthesized_aie_state();
            prepare_aie_work(work, &state);
            write_current_report(work, &state, 1);
            let runner = mock_aie_compile(work, 4096);

            synthesize(&aie_only_args(part, clock), &ctx_at(work), &runner)
                .expect("AIE-only synth");

            let persisted = work_io::load(work).expect("load state");
            assert!(!persisted.flow.synthed, "changed inputs: {part} at {clock}");
            assert!(persisted.floorplan.is_none());
            assert_eq!(
                persisted.graph, state.graph,
                "PL metrics remain typed state"
            );
            let report: serde_json::Value = serde_json::from_str(
                &fs_err::read_to_string(work.join("report.json")).expect("read stale report"),
            )
            .expect("parse stale report");
            assert_eq!(
                report["aie"]["per_kernel"]["tapa_aie_Add_0"]["program_bytes"], 1,
                "invalidated reports are not refreshed as current"
            );
        }
    }

    #[test]
    fn aie_only_does_not_publish_a_graph_with_an_ignored_pin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let mut state = synthesized_aie_state();
        state
            .graph
            .tasks
            .get_mut("Add")
            .expect("Add")
            .aie_location
            .push(tapa_ir::task::AieLocation {
                col: 4,
                row: 1,
                instance: None,
            });
        prepare_aie_work(work, &state);
        let graph = work.join("aie/hw/libadf.a");
        fs_err::create_dir_all(graph.parent().expect("parent")).expect("hw dir");
        fs_err::write(&graph, "previous graph").expect("old archive");
        let mut args = aie_only_args(AIE_PART, "3.33");
        args.aie_place = true;
        let error = synthesize(&args, &ctx_at(work), &mock_aie_compile(work, 4096))
            .expect_err("compiler placed Add at (1, 0)");
        assert!(
            error.to_string().contains("assigned tile (4, 1)"),
            "{error}"
        );
        assert!(
            !graph.exists(),
            "neither the old nor the rejected graph is packable"
        );
        let persisted = work_io::load(work).expect("load state");
        assert!(persisted.flow.synthed, "PL measurements are reusable");
        assert!(!persisted.flow.skip_aie, "pack must still require a graph");
    }

    #[test]
    fn aie_only_checks_the_mapping_even_without_a_top_report() {
        let mut misnamed = compiler_report();
        misnamed["blockTypes"]["kernel"]["function"] = "tapa_aie_Other_0".into();
        let mut extra = compiler_report();
        extra["blockTypes"]["in"] = serde_json::json!({"type": "plio"});
        extra["blockInstances"]["p"] =
            serde_json::json!({"blockType": "in", "logicalName": "unexpected"});
        extra["mapping"]["blockInstanceMapping"]["p"] =
            serde_json::json!({"plioInfo": {"column": 0, "direction": "pl2aie"}});
        for (report, diagnostic) in [(misnamed, "no placement reported"), (extra, "unexpected")] {
            let dir = tempfile::tempdir().expect("tempdir");
            let work = dir.path();
            prepare_aie_work(work, &synthesized_aie_state());
            let runner = mock_aie_compile(work, 4096);
            runner.attach_download(
                crate::util::utf8(work.join("aie/hw/Work/reports/compiler_report.json")),
                report.to_string().into_bytes(),
            );
            let error = synthesize(&aie_only_args(AIE_PART, "3.33"), &ctx_at(work), &runner)
                .expect_err("compiler mapped a different graph");
            assert!(error.to_string().contains(diagnostic), "{error}");
            assert!(!work.join("aie/hw/libadf.a").exists());
        }
    }

    #[test]
    fn failed_aie_only_build_keeps_the_previous_skip_policy() {
        for skip_aie in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let work = dir.path();
            let mut state = synthesized_aie_state();
            state.flow.skip_aie = skip_aie;
            prepare_aie_work(work, &state);
            let runner = MockToolRunner::new();
            runner.push_failure("aiecompiler", 1, "synthetic failure");

            synthesize(&aie_only_args(AIE_PART, "3.33"), &ctx_at(work), &runner)
                .expect_err("compiler failure");

            let persisted = work_io::load(work).expect("load state");
            assert_eq!(persisted.flow.skip_aie, skip_aie);
            assert!(persisted.flow.synthed, "unchanged PL results stay valid");
        }
    }

    /// `ToolRunner` stub that pre-stages a well-formed
    /// `project/<top>/syn/{report,verilog}` tree under `cwd` so
    /// `tapa_xilinx::run_hls`'s harvester succeeds.
    struct StubHls {
        responses: Mutex<Vec<(String, String)>>,
    }

    impl StubHls {
        fn new(responses: Vec<(String, String)>) -> Self {
            Self {
                responses: Mutex::new(responses),
            }
        }
    }

    impl ToolRunner for StubHls {
        fn run(&self, inv: &ToolInvocation) -> tapa_xilinx::Result<ToolOutput> {
            let cwd = inv.cwd.clone().expect("HLS sets cwd");
            // Route by TAPA_KERNEL_PATH_0's cpp basename so parallel
            // HLS dispatch (new default) stages each task under the
            // correct `project/<task>/syn/` tree. Queue is still
            // consulted for the verilog body content, keyed on top.
            let inferred_top = inv.env.get("TAPA_KERNEL_PATH_0").and_then(|p| {
                std::path::Path::new(&p.to_string())
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            });
            let mut q = self.responses.lock().expect("poisoned");
            let (top, body) = if let Some(name) = inferred_top {
                let idx = q.iter().position(|(t, _)| t == &name).unwrap_or_else(|| {
                    let queued_tops = q.iter().map(|(top, _)| top.as_str()).collect::<Vec<_>>();
                    panic!(
                        "StubHls: no response queued for inferred top `{name}`; queued \
                         tops: {queued_tops:?}"
                    );
                });
                let (_, body) = q.remove(idx);
                (name, body)
            } else {
                let (top, body) = q.first().cloned().expect("StubHls: no response queued");
                q.remove(0);
                (top, body)
            };
            let syn = cwd.join("project").join(&top).join("syn");
            fs_err::create_dir_all(syn.join("report")).expect("mkdir report");
            fs_err::create_dir_all(syn.join("verilog")).expect("mkdir verilog");
            fs_err::write(
                syn.join("report").join(format!("{top}_csynth.xml")),
                br#"<?xml version="1.0"?>
<profile>
  <UserAssignments>
    <TopModelName>X</TopModelName>
    <Part>xcvu37p</Part>
    <TargetClockPeriod>3.33</TargetClockPeriod>
  </UserAssignments>
  <PerformanceEstimates>
    <SummaryOfTimingAnalysis>
      <EstimatedClockPeriod>1.0</EstimatedClockPeriod>
    </SummaryOfTimingAnalysis>
  </PerformanceEstimates>
</profile>"#,
            )
            .expect("csynth.xml");
            fs_err::write(syn.join("verilog").join(format!("{top}.v")), body).expect("write v");
            Ok(ToolOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    /// Parallel HLS dispatch routes each invocation by the cpp basename in
    /// `TAPA_KERNEL_PATH_0`; an inferred top with no queued response is a
    /// stub-authoring bug and must panic loudly, naming both the inferred
    /// top and the queued tops.
    #[test]
    #[should_panic(
        expected = "StubHls: no response queued for inferred top `Mul`; queued tops: [\"Add\"]"
    )]
    fn stub_hls_panics_when_inferred_top_has_no_queued_response() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = StubHls::new(vec![("Add".into(), "module Add(); endmodule\n".into())]);
        let mut inv = ToolInvocation::new("vitis_hls");
        inv.cwd = Some(
            camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf-8 work dir"),
        );
        inv.env
            .insert("TAPA_KERNEL_PATH_0".into(), "/kernels/Mul.cpp".into());
        drop(runner.run(&inv));
    }

    #[test]
    fn hls_metrics_use_estimated_clock_and_clear_stale_total() {
        let mut task = Task {
            self_area: Some(Area {
                lut: 999,
                ..Area::default()
            }),
            total_area: Some(Area {
                lut: 999,
                ..Area::default()
            }),
            clock_period: Some(ClockPeriod::from_picoseconds(9990)),
            ..crate::testutil::task("Add")
        };
        let report = CsynthReport {
            top: "Add".to_string(),
            part: "xcvu37p".to_string(),
            target_clock_period_ns: "3.33".to_string(),
            estimated_clock_period_ns: "1.25".to_string(),
            area: Area {
                lut: 42,
                ff: 21,
                ..Area::default()
            },
        };

        apply_hls_metrics("Add", &mut task, &report).expect("apply metrics");

        assert_eq!(task.clock_period, Some(ClockPeriod::from_picoseconds(1250)));
        let area = task.self_area.expect("self area");
        assert_eq!(area.lut, 42);
        assert_eq!(area.ff, 21);
        assert!(
            task.total_area.is_none(),
            "stale post-synthesis totals must not survive a new HLS run"
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "integration test with many assertions"
    )]
    fn synth_writes_full_pipeline_artifacts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let mut state = WorkState::new(fixtures::vadd_design());
        state.flow.synthed = true;
        state.floorplan = Some(FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: BTreeMap::from([("Add_0".to_string(), tapa_ir::Coor::slot(0, 0))]),
            routes: Vec::new(),
            slot_usage: BTreeMap::from([((0, 0), Area::default())]),
        });
        work_io::store(work, &state).expect("store state");

        // The rewritten sources `tapa analyze` would have written; the
        // manifest in the stored state points at them.
        let rewritten = work.join(crate::tapacc::REWRITTEN_DIR);
        fs_err::create_dir_all(&rewritten).expect("mkdir rewritten");
        fs_err::write(rewritten.join("Add.cpp"), "void Add() {}\n").expect("write Add.cpp");
        fs_err::write(rewritten.join("VecAdd.cpp"), "void VecAdd() {}\n")
            .expect("write VecAdd.cpp");
        fixtures::write_manifest(work, &["Add.cpp", "VecAdd.cpp"]);

        // Two HLS invocations: the leaf `Add` and the upper-task shell
        // `VecAdd`. Iteration order is `BTreeMap` alphabetical order,
        // which matches the sorted order `tapa analyze` writes.
        let stub_module = |name: &str| -> String {
            format!(
                "module {name}(\n  input wire ap_clk,\n  input wire ap_rst_n,\n  \
                 input wire ap_start,\n  output wire ap_done,\n  output wire ap_idle,\n  \
                 output wire ap_ready\n);\nendmodule\n"
            )
        };
        let runner = StubHls::new(vec![
            ("Add".into(), stub_module("Add")),
            ("VecAdd".into(), stub_module("VecAdd")),
        ]);
        let ctx = ctx_at(work);
        let args = parse_synth(&[
            "--part-num",
            "xcvu37p-fsvh2892-2L-e",
            "--clock-period",
            "3.33",
        ]);
        synthesize(&args, &ctx, &runner).expect("native synth must succeed end-to-end");

        assert!(work.join("tapa.json").is_file(), "tapa.json must persist");
        assert!(
            work.join("templates_info.json").is_file(),
            "templates_info.json must persist"
        );
        assert!(
            work.join("hls/Add/verilog").is_dir(),
            "hls/Add/verilog must exist"
        );
        assert!(work.join("rtl").is_dir(), "rtl directory must exist");
        assert!(
            work.join("rtl/VecAdd.v").is_file(),
            "rtl/VecAdd.v must be emitted"
        );
        assert!(
            work.join("rtl/VecAdd_fsm.v").is_file(),
            "rtl/VecAdd_fsm.v must be emitted (upper task FSM)",
        );

        let templates = std::fs::read_to_string(work.join("templates_info.json")).expect("read");
        assert_eq!(templates, "{}");

        // The one state file carries both the resolved flow settings and the
        // graph that synth annotated in place.
        let persisted = work_io::load(work).expect("load persisted state");
        assert!(persisted.flow.synthed, "synthed flag must persist");
        assert!(
            persisted.floorplan.is_none(),
            "synth must invalidate a floorplan derived from the previous RTL",
        );
        assert_eq!(
            persisted.flow.part_num.as_deref(),
            Some("xcvu37p-fsvh2892-2L-e"),
        );
        assert_eq!(
            persisted.flow.clock_period,
            Some(ClockPeriod::from_picoseconds(3330))
        );
        assert_eq!(
            persisted.flow.platform, None,
            "no --platform was passed, so none must be recorded",
        );
        assert_eq!(
            persisted.graph.target,
            Target::XilinxHls,
            "the flow target must survive synth's rewrite",
        );
        let one_ns = Some(ClockPeriod::from_picoseconds(1000));
        assert_eq!(persisted.graph.tasks["Add"].clock_period, one_ns);
        assert_eq!(persisted.graph.tasks["VecAdd"].clock_period, one_ns);
        let report: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(work.join("report.json")).expect("read report"),
        )
        .expect("parse report");
        assert_eq!(report["performance"]["clock_period"], "1");
    }
}
