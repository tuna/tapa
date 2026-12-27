//! `run_native` orchestrator for `tapa synth`.
//!
//! The AIE-only branch returns after its graph build and optional report
//! refresh. Otherwise this threads device resolution → state persistence →
//! manifest staging → HLS runs → RTL codegen → final state persistence. Also
//! owns target and flag validation. Job planning lives in `hls_run`.

use tapa_ir::{ClockPeriod, Graph, WorkState};
use tapa_xilinx::{DeviceInfo, ToolRunner};

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work as work_io;

use super::device_resolve::resolve_device_info;
use super::hls_run::{hls_cflags, prune_inactive_hls_outputs, run_hls_for_tasks};
use super::hls_sources::stage_hls_sources;
use super::post_synth_util::emit_post_synth_util;
use super::report::{build_aie_section, write_top_report, AieSection};
use super::rtl_codegen::{
    generate_rtl_tree, publish_rtl_tree, write_templates_info, TaskHdlInputs,
};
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
    let (device, versal) = resolve_device_info(args, state.graph.target)?;
    if args.aie_place {
        let p = partition.as_mut().ok_or_else(|| {
            CliError::InvalidArg("`--aie-place` requires an AI Engine task".into())
        })?;
        tapa_floorplan::aie::place(p, &device.part_num)?;
    }
    // Decide whether a PL kernel exists before releasing any skipped partition.
    let has_pl = partition.is_none() || projected.is_some();
    let aie = partition.filter(|_| !args.skip_aie || args.aie_only);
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
    state.flow.versal = versal;
    state.flow.clock_period = Some(clock_period);
    // Keep the previous skip policy until an AIE-only rebuild succeeds.
    if !args.aie_only {
        state.flow.skip_aie = args.skip_aie;
    }
    work_io::store(&ctx.work_dir, &state)?;

    let graph_dir = crate::aie::dir(&ctx.work_dir, "hw");
    if aie.is_none() && graph_dir.exists() {
        // A graph left from an earlier run must not be packed with this one.
        fs_err::remove_dir_all(&graph_dir)?;
    }
    let kernel = projected.as_ref().unwrap_or(&state.graph);
    let aie_report = aie
        .map(|p| build_aie(args, ctx, runner, &state.graph, kernel, &p, clock_period))
        .transpose()?;
    let schema = &args.override_report_schema_version;
    let report =
        |kernel: &Graph| write_top_report(&ctx.work_dir, kernel, schema, aie_report.as_ref());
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
    if has_pl {
        let flatten = state.flow.flatten_hierarchy;
        let build = |kernel| build_pl(args, ctx, runner, kernel, &device, flatten);
        if let Some(kernel) = projected {
            projected = Some(build(kernel)?);
        } else {
            state.graph = build(state.graph)?;
        }
    } else {
        // Switching from rings to GMIO retires the PL shell and its measurements.
        for task in state.graph.tasks.values_mut() {
            task.clock_period = None;
            task.self_area = None;
            task.total_area = None;
        }
    }
    let kernel = projected.as_ref().unwrap_or(&state.graph);
    let timing = report(kernel)?;
    if !has_pl {
        prune_inactive_hls_outputs(&ctx.work_dir, &TaskHdlInputs::new())?;
        publish_rtl_tree(&ctx.work_dir, None)?;
    }
    write_templates_info(&ctx.work_dir, has_pl.then_some(kernel))?;
    if let Some(projected) = projected {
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
    if let Some((worst, task)) = timing.filter(|_| has_pl) {
        report_timing_summary(clock_period, worst, &task);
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
    pl_graph: Graph,
    device: &DeviceInfo,
    flatten_hierarchy: bool,
) -> Result<Graph> {
    let sources = stage_hls_sources(&ctx.work_dir, &pl_graph)?;

    let (pl_graph, hdl_inputs) = run_hls_for_tasks(
        runner,
        &ctx.work_dir,
        pl_graph,
        &sources,
        args,
        device,
        &hls_cflags(ctx.remote_config.is_some()),
    )?;
    let projection = flatten_hierarchy
        .then(|| tapa_ir::transforms::flatten_with_origins(&pl_graph))
        .transpose()
        .map_err(|error| CliError::Codegen(format!("cannot flatten the task graph: {error}")))?;
    let rtl = generate_rtl_tree(&ctx.work_dir, pl_graph, &hdl_inputs, projection)?;
    if !args.enable_synth_util {
        return Ok(rtl.design);
    }
    drop(hdl_inputs);
    emit_post_synth_util(
        &ctx.work_dir,
        rtl,
        &device.part_num,
        args.jobs,
        runner,
        &sources,
    )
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
    use crate::aie::{compile_job, device, dir, kernel_args, prepare};
    use tapa_xilinx::tools::aie::{pl_control, AieTarget};

    let ports = kernel_args(kernel)?;
    let platform = args.platform.as_deref();
    let mut job = compile_job(
        dir(&ctx.work_dir, "hw"),
        AieTarget::Hw,
        device(platform, args.part_num.as_deref())?,
        Some(clock_period),
    );
    job.pl_control = platform.is_some_and(pl_control::required);
    prepare(&ctx.work_dir, graph, partition, &ports, &mut job, None)?;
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
fn report_timing_summary(target: ClockPeriod, worst: ClockPeriod, worst_task: &str) {
    if worst == ClockPeriod::ZERO {
        log::info!(
            "HLS estimates 0.000 ns for `{worst_task}`. No frequency estimate is available."
        );
        return;
    }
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

    use tapa_ir::{Area, ArgCategory, FloorplanResult, SynthTarget, Target, Task, TaskLevel};
    use tapa_xilinx::{CsynthReport, MockToolRunner, ToolInvocation, ToolOutput};

    use crate::steps::synth::{
        fixtures::{self, area, parse_synth},
        hls_run::apply_hls_report,
    };
    use crate::testutil::{aie_compiler_report, aie_reports, ctx_at};

    fn synthesize(
        args: &SynthArgs,
        ctx: &CliContext,
        runner: &dyn ToolRunner,
    ) -> Result<WorkState> {
        run_native(args, ctx, runner, work_io::load(&ctx.work_dir)?)
    }

    const AIE_PART: &str = "xcvc1902-vsva2197-2MP-e-S";

    fn leaf(name: &str, synth: SynthTarget) -> Task {
        Task {
            readable_name: name.to_string(),
            synth,
            ..crate::testutil::task(name)
        }
    }

    /// One AIE leaf and a scalar PL control argument, without FIFOs.
    fn aie_work_state() -> WorkState {
        let mut state = crate::testutil::scalar_top();
        let top = state.graph.tasks.get_mut("Top").unwrap();
        top.level = TaskLevel::Upper;
        top.tasks.insert("Add".into(), fixtures::instances(1));
        state
            .graph
            .tasks
            .insert("Add".into(), leaf("Add", SynthTarget::Aie));
        state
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

    fn mock_aie_compile(work: &Path, program_bytes: u64) -> MockToolRunner {
        let runner = MockToolRunner::new();
        runner.push_ok("aiecompiler", ToolOutput::default());
        let graph = crate::aie::dir(work, "hw");
        runner.attach_download(graph.join("unverified.a"), b"compiled graph");
        for (name, contents) in aie_reports("Add_0", program_bytes) {
            runner.attach_download(graph.join(name), contents);
        }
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
        top.self_area = Some(area(7, 0));
        state
    }

    /// Refresh a previous report with a different program size, then
    /// inspect the checkpoint a subsequent pack would see.
    fn refresh_aie(work: &Path, state: &WorkState, part: &str, clock: &str) -> WorkState {
        prepare_aie_work(work, state);
        let (partition, projected) =
            tapa_ir::AiePartition::split(&state.graph, tapa_ir::TopFrames::Gmio)
                .expect("kernel graph");
        let partition = partition.expect("AIE partition");
        let kernel = projected.as_ref().unwrap_or(&state.graph);
        let aie = fixtures::add_mapping(1, 0, 1);
        let section = build_aie_section(aie, &partition, false).expect("check mapping");
        write_top_report(work, kernel, "", Some(&section)).expect("write report");

        let runner = mock_aie_compile(work, 4096);
        synthesize(&aie_only_args(part, clock), &ctx_at(work), &runner).expect("AIE-only synth");
        work_io::load(work).expect("load state")
    }

    #[test]
    fn aie_wrappers_keep_rewritten_sources_distinct_from_build_outputs() {
        use crate::aie::{compile_job, prepare};
        use tapa_xilinx::tools::aie::{graph::SimMain, AieDevice, AieTarget};

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let tree = work.join(crate::tapacc::REWRITTEN_DIR);
        fs_err::create_dir_all(tree.join("kernels")).unwrap();
        let output = dir.path().join("other/deep/sim");
        let mut state = aie_work_state();
        let partition = crate::aie::partition(&state).unwrap().unwrap();
        let graph = &mut state.graph;
        let mut build = |src: &str, target: &Path| {
            graph.tasks.get_mut("Add").unwrap().srcs = vec![src.into()];
            fs_err::write(tree.join(src), src).unwrap();
            let device = AieDevice::Part(AIE_PART.into());
            let target = crate::util::utf8(target);
            let mut job = compile_job(target, AieTarget::X86sim, device, None);
            let sim = Some(SimMain::default());
            prepare(&work, graph, &partition, &[], &mut job, sim)
        };
        for src in ["graph.cpp", "Add_0.cc", "kernels/Add_0.cc"] {
            build(src, &output).unwrap();
            let wrappers = output.join("kernels");
            let wrapper = fs_err::read_to_string(wrappers.join("Add_0.cc")).unwrap();
            let include = wrapper
                .lines()
                .find_map(|line| line.strip_prefix("#include \"")?.strip_suffix('"'))
                .unwrap();
            assert!(
                Path::new(include).is_relative(),
                "must relocate with the remote build"
            );
            assert_eq!(fs_err::read_to_string(wrappers.join(include)).unwrap(), src);
        }

        fs_err::write(work.join(crate::aie::BUILD_MARKER), []).unwrap();
        let error = build("graph.cpp", &work).expect_err("source inside old package");
        assert!(error.to_string().contains("would delete rewritten source"));
        assert!(tree.join("graph.cpp").is_file());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&output, tree.join("linked")).unwrap();
            build("linked/task.cpp", &output).expect_err("source through an alias");
            assert!(output.join("task.cpp").is_file());
        }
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
        let mut state = aie_work_state();
        state.graph.cflags = ["-DMODE=1", "-U", "MODE", "-D", "MODE=2", "-UMODE"]
            .map(str::to_string)
            .into();
        prepare_aie_work(work, &state);
        let runner = mock_aie_compile(work, 4096);
        let mut args = aie_only_args(AIE_PART, "3.33");
        args.enable_synth_util = true;

        synthesize(&args, &ctx_at(work), &runner).expect("AIE-only synth");
        assert_eq!(
            fs_err::read(work.join("aie/hw/libadf.a")).expect("published archive"),
            b"compiled graph"
        );

        let calls = runner.calls();
        let [compiler] = calls.as_slice() else {
            panic!("expected just aiecompiler, got {calls:?}");
        };
        assert_eq!(compiler.program, "aiecompiler");
        assert_eq!(
            compiler
                .local_args()
                .iter()
                .filter_map(|arg| arg.strip_prefix("--Xpreproc="))
                .collect::<Vec<_>>(),
            [
                "-DMODE=1",
                "-UMODE",
                "-DMODE=2",
                "-UMODE",
                "-DTAPA_TARGET_DEVICE_",
                "-DTAPA_TARGET_AIE_"
            ]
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
        let persisted = refresh_aie(work, &state, AIE_PART, "3.33");
        assert!(persisted.flow.synthed);
        assert!(!persisted.flow.skip_aie, "pack expects the new AIE sidecar");
        assert_eq!(persisted.floorplan, state.floorplan);
        assert_eq!(
            persisted.graph, state.graph,
            "typed PL metrics are preserved"
        );
        let report = fixtures::read_report(work);
        assert_eq!(
            report["aie"]["per_kernel"]["tapa_aie_Add_0"]["program_bytes"],
            4096
        );
        assert_eq!(report["performance"]["clock_period"], "2");
        assert_eq!(report["area"]["total"]["LUT"], 7);
    }

    #[test]
    fn only_full_gmio_synthesis_retires_ring_outputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let mut state = aie_work_state();
        let top = state.graph.tasks.get_mut("Top").unwrap();
        top.synth = SynthTarget::Aie;
        let mut input = crate::testutil::port("src", ArgCategory::Istream, "int", 32);
        top.ports.push(tapa_ir::Port {
            ring: Some(4),
            ..input.clone()
        });
        top.tasks.get_mut("Add").unwrap()[0]
            .args
            .insert("src".into(), tapa_ir::Arg::named("src", input.cat));
        input.frame = Some(16);
        state.graph.tasks.get_mut("Add").unwrap().ports.push(input);
        state
            .graph
            .tasks
            .insert("Old".into(), leaf("Old", SynthTarget::Ignore));
        let original = state.graph.clone();
        fixtures::write_sources(work, &["Top", "Add", "Old"]);
        let platform = versal_platform(work, "vck5000");
        let rings = parse_synth(&[
            "--platform",
            platform.to_str().unwrap(),
            "--skip-aie",
            "--keep-hls-work-dir",
        ]);
        let runner = StubHls(Mutex::new(vec!["Top"]));
        let ctx = ctx_at(work);
        let prior = run_native(&rings, &ctx, &runner, state).expect("ring synthesis");
        assert!(prior.graph.tasks["Top"].clock_period.is_some());

        // A template from an older analysis may still be in the work directory.
        fs_err::create_dir(work.join("template")).unwrap();
        let templates = work.join("templates_info.json");
        fs_err::write(&templates, r#"{"Old":[]}"#).unwrap();
        let refresh = aie_only_args(AIE_PART, "3.33");
        let partial = synthesize(&refresh, &ctx, &mock_aie_compile(work, 1)).unwrap();
        assert!(!partial.flow.synthed);
        assert_eq!(partial.graph, prior.graph);
        let retired = [
            "rtl",
            "template",
            "hls/Top/report",
            "hls/Top/verilog",
            "hls/Top/settings",
        ];
        for path in retired {
            assert!(work.join(path).exists(), "missing {path}");
        }
        assert!(fs_err::read_to_string(&templates).unwrap().contains("Old"));

        let args = parse_synth(&["--part-num", AIE_PART, "--clock-period", "3.33"]);
        synthesize(&args, &ctx, &mock_aie_compile(work, 1)).expect("graph-only synth");
        let persisted = work_io::load(work).unwrap();
        assert!(persisted.flow.synthed);
        assert_eq!(persisted.graph, original);
        let report = fixtures::read_report(work);
        assert_eq!(report["performance"]["clock_period"], "0");
        assert_eq!(report["area"]["total"], serde_json::json!({}));
        for path in retired {
            assert!(!work.join(path).exists(), "stale {path}");
        }
        assert!(work.join("hls/Top/project/run_hls.tcl").is_file());
        assert_eq!(fs_err::read_to_string(templates).unwrap(), "{}");

        synthesize(&refresh, &ctx, &mock_aie_compile(work, 4096))
            .expect("refresh graph-only synth");
        let report = fixtures::read_report(work);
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
            let persisted = refresh_aie(work, &state, part, clock);
            assert!(!persisted.flow.synthed, "changed inputs: {part} at {clock}");
            assert!(persisted.floorplan.is_none());
            assert_eq!(
                persisted.graph, state.graph,
                "PL metrics remain typed state"
            );
            let report = fixtures::read_report(work);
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
        let misnamed = aie_compiler_report("Other_0");
        let mut extra = aie_compiler_report("Add_0");
        extra["blockTypes"]["in"] = serde_json::json!({"type": "plio"});
        extra["blockInstances"]["p"] =
            serde_json::json!({"blockType": "in", "logicalName": "unexpected"});
        extra["mapping"]["blockInstanceMapping"]["p"] =
            serde_json::json!({"plioInfo": {"column": 0, "direction": "pl2aie"}});
        for (entry, report, diagnostic) in [
            (None, misnamed, "no placement reported"),
            (None, extra, "unexpected"),
            (
                Some("::tapa_aie_Add_0"),
                aie_compiler_report("Add_0"),
                "no placement reported for `tapa_kernel_Add_0`",
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let work = dir.path();
            let mut state = synthesized_aie_state();
            state.graph.tasks.get_mut("Add").unwrap().aie_entry = entry.map(String::from);
            prepare_aie_work(work, &state);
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
    struct StubHls(Mutex<Vec<&'static str>>);

    impl ToolRunner for StubHls {
        fn run(&self, inv: &ToolInvocation) -> tapa_xilinx::Result<ToolOutput> {
            let cwd = inv.cwd.as_ref().expect("HLS sets cwd");
            // Jobs can arrive in either order. Match each source basename
            // to a queued top, falling back to queue order without a source.
            let top = {
                let mut queued = self.0.lock().expect("poisoned");
                let source = inv.env.get("TAPA_KERNEL_PATH_0").map(ToString::to_string);
                let name = source
                    .as_deref()
                    .and_then(|path| camino::Utf8Path::new(path).file_stem());
                let index = name.map_or(0, |name| {
                    queued.iter().position(|&top| top == name).unwrap_or_else(|| {
                        panic!("StubHls: no response queued for inferred top `{name}`; queued tops: {queued:?}")
                    })
                });
                assert!(!queued.is_empty(), "StubHls: no response queued");
                queued.remove(index)
            };
            let syn = cwd.join("project").join(top).join("syn");
            fs_err::create_dir_all(syn.join("report")).expect("mkdir report");
            fs_err::create_dir_all(syn.join("verilog")).expect("mkdir verilog");
            fs_err::write(
                syn.join("report").join(format!("{top}_csynth.xml")),
                fixtures::csynth_xml(top, "1.0", Some((7, 1))),
            )
            .expect("csynth.xml");
            fs_err::write(
                syn.join("verilog").join(format!("{top}.v")),
                fixtures::stub_module(top),
            )
            .expect("write v");
            Ok(ToolOutput::default())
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
        let runner = StubHls(Mutex::new(vec!["Add"]));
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
            self_area: Some(area(999, 0)),
            total_area: Some(area(999, 0)),
            clock_period: Some(ClockPeriod::from_picoseconds(9990)),
            ..crate::testutil::task("Add")
        };
        let report = CsynthReport {
            top: "Add".to_string(),
            part: "xcvu37p".to_string(),
            target_clock_period_ns: "3.33".to_string(),
            estimated_clock_period_ns: "1.25".to_string(),
            area: area(42, 21),
        };

        apply_hls_report(&mut task, "Add", &report).expect("read metrics");

        assert_eq!(task.clock_period, Some(ClockPeriod::from_picoseconds(1250)));
        let area = task.self_area.expect("self area");
        assert_eq!(area.lut, 42);
        assert_eq!(area.ff, 21);
        assert!(
            task.total_area.is_none(),
            "stale post-synthesis totals must not survive a new HLS run"
        );
    }

    fn versal_platform(work: &Path, name: &str) -> std::path::PathBuf {
        let platform = work.join(name);
        let hw = platform.join("hw");
        std::fs::create_dir_all(&hw).unwrap();
        let hpfm = br#"<platformInfo><deviceInfo name="xcvc1902" architecture="versal"/>
              <clock id="0" period="3.2"/></platformInfo>"#;
        let archive = crate::testutil::zip_bytes([("shell.hpfm", hpfm.as_slice())]);
        std::fs::write(hw.join("hw.xsa"), archive).unwrap();
        platform
    }

    #[test]
    fn vitis_synthesis_records_the_platform_architecture() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let platform = versal_platform(work, "shell");
        let mut graph = fixtures::vadd_design();
        graph.target = Target::XilinxVitis;
        let names = vec!["Add", "VecAdd"];
        fixtures::write_sources(work, &names);
        let runner = StubHls(Mutex::new(names));
        let args = parse_synth(&[
            "--platform",
            platform.to_str().unwrap(),
            "--part-num",
            "xcvu37p",
        ]);
        let state = run_native(&args, &ctx_at(work), &runner, WorkState::new(graph)).unwrap();
        assert_eq!(state.flow.part_num.as_deref(), Some("xcvu37p"));
        assert_eq!(work_io::load(work).unwrap().flow.versal, Some(true));
    }

    #[test]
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

        let names = vec!["Add", "VecAdd"];
        fixtures::write_sources(work, &names);
        let runner = StubHls(Mutex::new(names));
        let ctx = ctx_at(work);
        let args = parse_synth(&[
            "--part-num",
            "xcvu37p-fsvh2892-2L-e",
            "--clock-period",
            "3.33",
        ]);
        synthesize(&args, &ctx, &runner).expect("native synth must succeed end-to-end");

        for path in [
            "tapa.json",
            "templates_info.json",
            "rtl/VecAdd.v",
            "rtl/VecAdd_fsm.v",
        ] {
            assert!(work.join(path).is_file(), "missing file {path}");
        }
        for path in ["hls/Add/verilog", "rtl"] {
            assert!(work.join(path).is_dir(), "missing directory {path}");
        }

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
        let report = fixtures::read_report(work);
        assert_eq!(report["performance"]["clock_period"], "1");
    }
}
