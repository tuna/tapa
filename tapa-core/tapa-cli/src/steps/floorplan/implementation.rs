//! Isolated implementation and frequency selection for floorplan candidates.

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_floorplan::device::select::select_device;
use tapa_floorplan::ExactDseResourceCaps;
use tapa_ir::{AiePartition, FloorplanResult, Target, WorkState};
use tapa_xilinx::{
    run_vitis_link_with_task, target_frequency_mhz, KernelTiming, LinkOutput, RoutedTiming,
    ToolRunner, VitisLinkJob, VitisLinkMode, XilinxError,
};

use crate::error::{CliError, Result};
use crate::state::json;
use crate::steps::link::{run_plan, LinkPlan, PlBackend, PlTarget};
use crate::steps::pack::stamp_cosim_port_metadata;
use crate::steps::pack::vitis_packaging::{package_prepared_slash_zip, VitisPackage};
use crate::steps::synth::rtl_codegen::{stage_rtl_tree, TaskHdlInputs};

use super::{FLOORPLAN_CONNECTIVITY, FLOORPLAN_XDC};

pub(super) const IMPLEMENTATION_TIMING_REPORT: &str = "floorplan-timing.rpt";
pub(super) const IMPLEMENTATION_METRICS: &str = "floorplan-metrics.json";
const IMPLEMENTATION_BITSTREAM: &str = "floorplan.vbin";

const CANDIDATE_ROOT: &str = "dse";
const CANDIDATE_DIAGNOSTICS: &str = "candidates.json";
const CANDIDATE_DIAGNOSTIC: &str = "candidate.json";

/// Ordinary planning may relax one starting cap. Exact DSE holds the
/// planner to a pair of resource limits.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(into = "CapReport")]
pub(super) enum CandidateCaps {
    Relaxing(f64),
    Exact(ExactDseResourceCaps),
}

#[derive(Serialize)]
struct CapReport {
    requested_utilization_cap: f64,
    effective_block_utilization_cap: Option<f64>,
    multilevel_block_margin_applied: bool,
    utilization_cap_policy: &'static str,
}

impl From<CandidateCaps> for CapReport {
    fn from(caps: CandidateCaps) -> Self {
        let (logic, block, margin, policy) = match caps {
            CandidateCaps::Relaxing(logic) => (logic, None, false, "relaxing"),
            CandidateCaps::Exact(caps) => (
                caps.logic_utilization_cap,
                Some(caps.effective_block_utilization_cap),
                caps.multilevel_block_margin_applied,
                "exact",
            ),
        };
        Self {
            requested_utilization_cap: logic,
            effective_block_utilization_cap: block,
            multilevel_block_margin_applied: margin,
            utilization_cap_policy: policy,
        }
    }
}

impl fmt::Display for CandidateCaps {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let caps = CapReport::from(*self);
        let precision = out.precision().unwrap_or(3);
        let logic = caps.requested_utilization_cap;
        let policy = caps.utilization_cap_policy;
        write!(out, "{policy} logic cap {logic:.precision$}")?;
        if let Some(block) = caps.effective_block_utilization_cap {
            write!(out, ", effective block cap {block:.precision$}")?;
        }
        if caps.multilevel_block_margin_applied {
            out.write_str(", multilevel block margin applied")?;
        }
        Ok(())
    }
}

/// One plan ready for isolated RTL generation and implementation.
#[derive(Debug)]
pub(super) struct PlannedCandidate {
    pub index: usize,
    pub caps: CandidateCaps,
    pub realized_max_utilization: f64,
    pub floorplan: FloorplanResult,
}

/// Planning and implementation keep the sweep order. Rejections retain
/// their diagnostic and bypass the remaining work for that candidate.
pub(super) type Attempt<T> = std::result::Result<T, CandidateDiagnostic>;

/// Validate the implementation-only parts of the persisted synthesis target.
pub(super) fn validate_target(state: &WorkState, args: &super::FloorplanArgs) -> Result<PlTarget> {
    let flow = state.graph.target;
    if !matches!(flow, Target::XilinxVitis | Target::XilinxSlash) {
        return Err(CliError::InvalidArg(
            "`--run-impl` and `--dse` require the `xilinx-vitis` or `xilinx-slash` target"
                .to_string(),
        ));
    }

    let part_num = state.flow.part_num.as_deref().ok_or_else(|| {
        CliError::InvalidArg(
            "implementation requires a synthesized target part; rerun `tapa synth`".to_string(),
        )
    })?;
    let platform = state.flow.platform.as_deref().ok_or_else(|| {
        CliError::InvalidArg(
            "implementation requires synthesis with `--platform <installed-platform-name>`"
                .to_string(),
        )
    })?;
    if flow == Target::XilinxVitis && !is_logical_platform_name(platform) {
        return Err(CliError::InvalidArg(format!(
            "implementation platform `{platform}` must be an installed platform name, not a path",
        )));
    }

    let clock_period = state.flow.clock_period.ok_or_else(|| {
        CliError::InvalidArg(
            "implementation requires a synthesized target clock period; rerun `tapa synth`"
                .to_string(),
        )
    })?;
    let target_mhz = target_frequency_mhz(clock_period)
        .map_err(|error| CliError::InvalidArg(error.to_string()))?;

    let target = PlTarget::resolve(state, &args.programs, target_mhz, args.vivado_threads)?;
    let shell = match &target.backend {
        PlBackend::Slash { platform, .. } => Some(platform.shell),
        PlBackend::Vitis { .. } => None,
    };
    tapa_floorplan::device::select_device_with_shell(part_num, shell)
        .map_err(|error| CliError::Floorplan(error.to_string()))?;
    Ok(target)
}

/// Measure the largest realized resource fraction in a completed floorplan.
pub(super) fn realized_max_utilization(floorplan: &FloorplanResult) -> Result<f64> {
    let device =
        select_device(&floorplan.device).map_err(|error| CliError::Floorplan(error.to_string()))?;
    tapa_floorplan::dse::maximum_realized_utilization(floorplan, &device)
        .map_err(|error| CliError::Floorplan(error.to_string()))
}

fn is_logical_platform_name(platform: &str) -> bool {
    !platform.is_empty()
        && platform == platform.trim()
        && !platform.contains(['/', '\\'])
        && !platform.to_ascii_lowercase().ends_with(".xpfm")
}

fn candidate_worker_count(requested_jobs: usize, candidate_count: usize) -> usize {
    requested_jobs.min(candidate_count)
}

/// Only the top's ports differ in the SLASH cosim checkpoint. All candidates
/// borrow the same stamped state. Publish the original ports after selection.
pub(super) fn with_package_state<T>(
    mut state: WorkState,
    implement: bool,
    run: impl FnOnce(&WorkState) -> Result<T>,
) -> Result<(WorkState, T)> {
    let graph = &state.graph;
    let mut original = None;
    if implement && graph.target == Target::XilinxSlash {
        original = graph.tasks.get(&graph.top).map(|top| top.ports.clone());
        state = stamp_cosim_port_metadata(state);
    }
    let result = run(&state)?;
    if let Some(ports) = original {
        let graph = &mut state.graph;
        let top = graph.tasks.get_mut(&graph.top).expect("unchanged top");
        top.ports = ports;
    }
    Ok((state, result))
}

/// Each worker borrows the same design and parsed modules. Only the
/// candidate's placement and generated files differ within a sweep.
pub(super) struct Implementation<'a> {
    pub runner: &'a dyn ToolRunner,
    pub work_dir: &'a Path,
    pub state: &'a WorkState,
    pub partition: Option<&'a AiePartition>,
    pub rtl: &'a TopologyWithRtl<&'a tapa_ir::Design>,
    pub hdl_inputs: &'a TaskHdlInputs,
    pub connectivity: Option<&'a [u8]>,
    pub target: &'a PlTarget,
}

impl Implementation<'_> {
    pub(super) fn run(
        &self,
        candidates: Vec<Attempt<PlannedCandidate>>,
        jobs: usize,
    ) -> Result<(FloorplanResult, WinnerMetrics)> {
        recreate_candidate_root(self.work_dir)?;
        let top = self.rtl.design.tasks.get(&self.rtl.design.top);
        run_sweep(self.work_dir, candidates, jobs, |candidate| {
            let (output, job) = self.implement_one(&candidate, top).map_err(|error| {
                CandidateDiagnostic::planned(&candidate, Err(error.to_string()))
            })?;
            ImplementedCandidate::from_link(candidate, output, job)
        })?
        .finish(self.runner, self.target.target_mhz, top)
    }

    fn implement_one(
        &self,
        candidate: &PlannedCandidate,
        top: Option<&tapa_ir::Task>,
    ) -> Result<(LinkOutput, Option<Box<VitisLinkJob>>)> {
        let paths = CandidatePaths::new(self.work_dir, candidate.index);
        paths.create()?;

        log::info!(
            "floorplan candidate_{:03} [1/3]: preparing RTL ({}, realized max utilization {:.3})",
            candidate.index,
            candidate.caps,
            candidate.realized_max_utilization,
        );
        let floorplan = &candidate.floorplan;
        stage_rtl_tree(&paths.root, self.rtl, self.hdl_inputs, Some(floorplan))?.publish()?;

        let xdc = super::render_xdc(floorplan, self.rtl.data_design())?;
        json::write_bytes_atomic(&paths.constraints, FLOORPLAN_XDC, xdc.as_bytes())?;
        if let Some(bytes) = self.connectivity {
            json::write_bytes_atomic(&paths.constraints, FLOORPLAN_CONNECTIVITY, bytes)?;
        }

        let plan = self.prepare_link(&paths, floorplan)?;
        log::info!(
            "floorplan candidate_{:03} [3/3]: running implementation",
            candidate.index
        );
        let output = run_plan(self.runner, &plan, top)?;
        let job = if let LinkPlan::Vitis(job) = plan {
            Some(Box::new(job))
        } else {
            None
        };
        Ok((output, job))
    }

    fn prepare_link(
        &self,
        paths: &CandidatePaths,
        floorplan: &FloorplanResult,
    ) -> Result<LinkPlan> {
        let top = &self.rtl.design.top;
        let (package, extension) = match self.target.backend {
            PlBackend::Vitis { .. } => {
                log::info!("floorplan candidate [2/3]: packaging XO with Vivado");
                let xo = VitisPackage {
                    work_dir: self.work_dir,
                    state: self.state,
                    design: self.rtl.design,
                    partition: self.partition,
                    target_mhz: self.target.target_mhz,
                }
                .write(
                    self.runner,
                    &paths.rtl,
                    &paths.package.join(format!("{top}.xo")),
                    Some(&paths.root),
                )?;
                (xo, "xclbin")
            }
            PlBackend::Slash { .. } => {
                log::info!("floorplan candidate [2/3]: packaging SLASH ZIP with Vivado");
                let zip = package_prepared_slash_zip(
                    self.runner,
                    self.state,
                    &paths.rtl,
                    &paths.package.join(format!("{top}.zip")),
                    self.work_dir,
                    Some((self.rtl.design, floorplan)),
                )?;
                (zip, "vbin")
            }
        };
        let mut plan = self.target.plan(
            top,
            &paths.link,
            package,
            &paths
                .link
                .join("artifacts")
                .join(format!("{top}.{extension}")),
            self.connectivity
                .map(|_| paths.constraints.join(FLOORPLAN_CONNECTIVITY))
                .as_deref(),
            Some(&paths.constraints.join(FLOORPLAN_XDC)),
        )?;
        // AI Engine sidecars require a full Vitis link, including the XSA package.
        if let (LinkPlan::Vitis(job), None) = (&mut plan, self.partition) {
            job.mode = VitisLinkMode::PostRouteTiming;
        }
        Ok(plan)
    }
}

/// A completed candidate with timing that qualifies for ranking.
#[derive(Debug)]
struct ImplementedCandidate {
    candidate: PlannedCandidate,
    bitstream: camino::Utf8PathBuf,
    stdout: String,
    stderr: String,
    /// Only a post-route exploration still needs a full link after selection.
    pending_link: Option<Box<VitisLinkJob>>,
    /// Exploration timing drives ranking; the final Vitis link replaces it
    /// before artifact and metrics publication.
    timing: RoutedTiming,
}

impl ImplementedCandidate {
    /// Accept one completed implementation into DSE, or explain why it cannot
    /// rank: concrete hardware timing with finite Fmax is required, and setup
    /// timing must be met except for SLASH, which ranks by Fmax alone.
    fn from_link(
        candidate: PlannedCandidate,
        output: LinkOutput,
        vitis_job: Option<Box<VitisLinkJob>>,
    ) -> Attempt<Self> {
        let reject = |reason| CandidateDiagnostic::planned(&candidate, Err(reason));
        let timing = output
            .timing
            .ok_or_else(|| reject(XilinxError::MissingHardwareTiming.to_string()))?;
        let kernel = timing.kernel;
        if !kernel.fmax_mhz.is_finite() {
            return Err(reject(format!(
                "implementation reported non-finite Fmax `{}` MHz",
                kernel.fmax_mhz
            )));
        }
        if vitis_job.is_none() || kernel.wns_ns >= 0.0 {
            return Ok(Self {
                candidate,
                bitstream: output.bitstream,
                stdout: output.stdout,
                stderr: output.stderr,
                pending_link: vitis_job.filter(|job| job.mode == VitisLinkMode::PostRouteTiming),
                timing,
            });
        }
        Err(reject(format!(
            "Vitis candidate missed setup timing (WNS {} ns, Fmax {} MHz)",
            kernel.wns_ns, kernel.fmax_mhz
        )))
    }

    fn outranks(&self, other: &Self) -> bool {
        self.timing
            .kernel
            .fmax_mhz
            .total_cmp(&other.timing.kernel.fmax_mhz)
            .then(other.candidate.index.cmp(&self.candidate.index))
            .is_gt()
    }

    /// Only the winning PL-only Vitis candidate needs a full link. Its final
    /// timing feeds the published metrics, while diagnostics retain exploration
    /// timing. Release the job before regenerating the winner's RTL.
    fn finish(
        mut self,
        runner: &dyn ToolRunner,
        target_mhz: u32,
        top: Option<&tapa_ir::Task>,
    ) -> Result<(FloorplanResult, WinnerMetrics)> {
        if let Some(mut job) = self.pending_link {
            job.mode = VitisLinkMode::Full;
            log::info!(
                "floorplan candidate_{:03}: running final full Vitis link",
                self.candidate.index,
            );
            let output = run_vitis_link_with_task(runner, &job, top)?;
            self.timing = output.timing.ok_or(XilinxError::MissingHardwareTiming)?;
            self.bitstream = output.bitstream;
        }
        let metrics = WinnerMetrics {
            candidate_index: self.candidate.index,
            caps: self.candidate.caps,
            realized_max_utilization: self.candidate.realized_max_utilization,
            target_mhz,
            timing: self.timing.kernel,
            timing_closed: self.timing.kernel.wns_ns >= 0.0,
            timing_report: IMPLEMENTATION_TIMING_REPORT,
            source_report: self.timing.report,
            source_bitstream: self.bitstream,
        };
        Ok((self.candidate.floorplan, metrics))
    }
}

/// Published metrics and the two artifacts to copy into the work directory.
#[derive(Debug, Serialize)]
pub(super) struct WinnerMetrics {
    candidate_index: usize,
    #[serde(flatten)]
    caps: CandidateCaps,
    realized_max_utilization: f64,
    target_mhz: u32,
    #[serde(flatten)]
    timing: KernelTiming,
    timing_closed: bool,
    timing_report: &'static str,
    #[serde(skip)]
    source_report: camino::Utf8PathBuf,
    #[serde(skip)]
    source_bitstream: camino::Utf8PathBuf,
}

impl WinnerMetrics {
    pub(super) fn publish_artifacts(&self, work_dir: &Path) -> Result<()> {
        let bitstream_name = if self.source_bitstream.extension() == Some("xclbin") {
            "floorplan.xclbin"
        } else {
            IMPLEMENTATION_BITSTREAM
        };
        for (source, name) in [
            (&self.source_report, self.timing_report),
            (&self.source_bitstream, bitstream_name),
        ] {
            json::write_atomic(work_dir, name, |file| {
                let mut input = fs_err::File::open(source.as_std_path())?;
                std::io::copy(&mut input, file)?;
                file.sync_all()
            })?;
        }
        write_json(work_dir, IMPLEMENTATION_METRICS, self)
    }

    pub(super) fn log_selection(&self, work_dir: &Path) {
        log::info!(
            "selected floorplan candidate_{:03}: {}, realized max utilization {:.3}, achieved Fmax {:.3} MHz; metrics at {}",
            self.candidate_index,
            self.caps,
            self.realized_max_utilization,
            self.timing.fmax_mhz,
            work_dir.join(IMPLEMENTATION_METRICS).display(),
        );
    }
}

/// Workers publish to disjoint directories and retain only the best completed
/// plan. Sweep order still determines diagnostic order and the first I/O error.
fn run_sweep<T: Send>(
    work_dir: &Path,
    plans: Vec<Attempt<T>>,
    jobs: usize,
    implement: impl Fn(T) -> Attempt<ImplementedCandidate> + Send + Sync,
) -> Result<ImplementedCandidate> {
    let feasible = plans.iter().filter(|c| c.is_ok()).count();
    let workers = candidate_worker_count(jobs, feasible);
    let infeasible = plans.len() - feasible;
    log::info!(
        "floorplan implementation: {feasible} feasible and {infeasible} infeasible candidate(s), {workers} worker(s)",
    );
    let winner = Mutex::new(None);
    let diagnostics = crate::util::run_ordered(
        plans,
        workers,
        "DSE implementation",
        CliError::Floorplan,
        |plan| record_candidate(work_dir, plan.and_then(&implement), &winner),
    )?
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    write_json(
        &work_dir.join(CANDIDATE_ROOT),
        CANDIDATE_DIAGNOSTICS,
        &diagnostics,
    )?;
    winner
        .into_inner()
        .expect("winner lock poisoned")
        .ok_or_else(|| all_failed_error(diagnostics))
}

fn record_candidate(
    work_dir: &Path,
    outcome: Attempt<ImplementedCandidate>,
    winner: &Mutex<Option<ImplementedCandidate>>,
) -> Result<CandidateDiagnostic> {
    let (diagnostic, success) = match outcome {
        Err(d) if d.status == CandidateStatus::Infeasible => return Ok(d),
        Err(d) => (d, None),
        Ok(done) => (
            CandidateDiagnostic::planned(&done.candidate, Ok(done.timing.kernel)),
            Some(done),
        ),
    };
    let index = diagnostic.index;
    let root = candidate_root(work_dir, index);
    write_json(&root, CANDIDATE_DIAGNOSTIC, &diagnostic)?;
    if let Some(mut done) = success {
        for (name, log) in [
            ("vitis.stdout.log", &mut done.stdout),
            ("vitis.stderr.log", &mut done.stderr),
        ] {
            json::write_bytes_atomic(&root, name, std::mem::take(log).as_bytes())?;
        }
        log::info!(
            "floorplan candidate_{index:03}: implementation completed at {:.3} MHz",
            done.timing.kernel.fmax_mhz,
        );
        let mut best = winner.lock().expect("winner lock poisoned");
        if best.as_ref().is_none_or(|current| done.outranks(current)) {
            *best = Some(done);
        }
    } else {
        log::warn!(
            "floorplan candidate_{index:03}: implementation failed. Diagnostics in {}",
            root.display(),
        );
    }
    Ok(diagnostic)
}

fn all_failed_error(diagnostics: Vec<CandidateDiagnostic>) -> CliError {
    let mut message = String::new();
    let mut prefix = "no floorplan candidate completed implementation: ";
    for d in diagnostics {
        let Some(error) = d.error else { continue };
        write!(
            message,
            "{prefix}candidate_{:03} ({:.9}): {error}",
            d.index, d.caps
        )
        .expect("write String");
        prefix = "; ";
    }
    if message.is_empty() {
        message.push_str("no floorplan candidates were available for implementation");
    }
    CliError::Floorplan(message)
}

fn write_json(root: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    json::write_bytes_atomic(root, name, &json::pretty_bytes(value)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CandidateStatus {
    Succeeded,
    Failed,
    Infeasible,
}

#[derive(Debug, Serialize)]
pub(super) struct CandidateDiagnostic {
    index: usize,
    #[serde(flatten)]
    caps: CandidateCaps,
    realized_max_utilization: Option<f64>,
    status: CandidateStatus,
    fmax_mhz: Option<f64>,
    achieved_period_ns: Option<f64>,
    timing_closed: Option<bool>,
    error: Option<String>,
}

impl CandidateDiagnostic {
    fn planned(
        candidate: &PlannedCandidate,
        result: std::result::Result<KernelTiming, String>,
    ) -> Self {
        let (status, timing, error) = match result {
            Ok(timing) => (CandidateStatus::Succeeded, Some(timing), None),
            Err(error) => (CandidateStatus::Failed, None, Some(error)),
        };
        Self {
            index: candidate.index,
            caps: candidate.caps,
            realized_max_utilization: Some(candidate.realized_max_utilization),
            status,
            fmax_mhz: timing.map(|t| t.fmax_mhz),
            achieved_period_ns: timing.map(|t| t.achieved_period_ns),
            timing_closed: timing.map(|t| t.wns_ns >= 0.0),
            error,
        }
    }

    pub(super) fn infeasible(index: usize, caps: ExactDseResourceCaps) -> Self {
        Self {
            index,
            caps: CandidateCaps::Exact(caps),
            realized_max_utilization: None,
            status: CandidateStatus::Infeasible,
            fmax_mhz: None,
            achieved_period_ns: None,
            timing_closed: None,
            error: Some("exact planning infeasible".to_string()),
        }
    }
}

struct CandidatePaths {
    root: PathBuf,
    rtl: PathBuf,
    package: PathBuf,
    constraints: PathBuf,
    link: PathBuf,
}

impl CandidatePaths {
    fn new(work_dir: &Path, index: usize) -> Self {
        let root = candidate_root(work_dir, index);
        Self {
            rtl: root.join("rtl"),
            package: root.join("package"),
            constraints: root.join("constraints"),
            link: root.join("link"),
            root,
        }
    }

    fn create(&self) -> Result<()> {
        for directory in [
            &self.rtl,
            &self.package,
            &self.constraints,
            &self.link.join("artifacts/reports"),
            &self.link.join("artifacts/logs"),
        ] {
            fs_err::create_dir_all(directory)?;
        }
        Ok(())
    }
}

fn candidate_root(work_dir: &Path, index: usize) -> PathBuf {
    work_dir
        .join(CANDIDATE_ROOT)
        .join(format!("candidate_{index:03}"))
}

/// Clear the sweep once. Each worker owns a distinct candidate index.
fn recreate_candidate_root(work_dir: &Path) -> Result<()> {
    let dir = work_dir.join(CANDIDATE_ROOT);
    match fs_err::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs_err::create_dir_all(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{state_with_top, top_task};
    use tapa_ir::{Area, ClockPeriod, TaskLevel};
    use tapa_xilinx::{run_vitis_link, MockToolRunner, ToolInvocation, ToolOutput};

    const TIMING_REPORT: &[u8] = b"
| Clock Summary
| -------------

Clock   Waveform(ns)         Period(ns)      Frequency(MHz)
-----   ------------         ----------      --------------
ap_clk  {0.000 1.667}        3.333           300.030

| Intra Clock Table
| -----------------

Clock             WNS(ns)      TNS(ns)
-----             -------      -------
ap_clk              0.400        0.000

";

    struct SlashZipPackRunner;

    impl ToolRunner for SlashZipPackRunner {
        fn run(&self, invocation: &ToolInvocation) -> tapa_xilinx::Result<ToolOutput> {
            assert_eq!(invocation.program, "vivado");
            let work = invocation.cwd.as_ref().expect("Vivado work directory");
            let ip = work.join("tmp_ip_dir");
            fs_err::create_dir_all(&ip)?;
            fs_err::write(ip.join("component.xml"), "<component/>")?;
            Ok(ToolOutput::default())
        }
    }

    fn read_json(path: PathBuf) -> serde_json::Value {
        let bytes = fs_err::read(path).expect("read floorplan report");
        serde_json::from_slice(&bytes).expect("parse floorplan report")
    }

    fn read_diagnostics(dir: &Path) -> serde_json::Value {
        read_json(dir.join(CANDIDATE_ROOT).join(CANDIDATE_DIAGNOSTICS))
    }

    fn exact_caps(logic: f64, block: f64) -> ExactDseResourceCaps {
        ExactDseResourceCaps {
            logic_utilization_cap: logic,
            effective_block_utilization_cap: block,
            multilevel_block_margin_applied: true,
        }
    }

    fn floorplan() -> FloorplanResult {
        crate::testutil::mock_floorplan_result("u280", (2, 3))
    }

    fn completed_link(index: usize, fmax_mhz: f64) -> (PlannedCandidate, LinkOutput) {
        let timing = KernelTiming {
            reported_target_period_ns: 3.0,
            reported_target_mhz: 333.0,
            wns_ns: 0.0,
            achieved_period_ns: 1000.0 / fmax_mhz,
            fmax_mhz,
        };
        (
            PlannedCandidate {
                index,
                caps: CandidateCaps::Exact(exact_caps(0.9, 1.0)),
                realized_max_utilization: 0.8,
                floorplan: floorplan(),
            },
            LinkOutput {
                bitstream: format!("candidate_{index:03}.vbin").into(),
                requested_mhz: 333,
                recorded_mhz: 333.0,
                timing: Some(RoutedTiming {
                    kernel: timing,
                    report: format!("candidate_{index:03}.rpt").into(),
                }),
                stdout: String::new(),
                stderr: String::new(),
            },
        )
    }

    fn success(index: usize, fmax_mhz: f64) -> ImplementedCandidate {
        let (candidate, output) = completed_link(index, fmax_mhz);
        ImplementedCandidate::from_link(candidate, output, None).expect("successful link")
    }

    fn vitis_target(versal: bool) -> PlTarget {
        PlTarget {
            backend: PlBackend::Vitis {
                platform: "xilinx_test_platform".into(),
                vpp: "v++".into(),
                versal,
            },
            target_mhz: 300,
            jobs: 2,
        }
    }

    fn single_kernel(target: Target, part: &str) -> WorkState {
        let mut state = crate::testutil::scalar_top();
        state.graph.target = target;
        state.flow.part_num = Some(part.into());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));

        state
    }

    fn queue_link(runner: &MockToolRunner, job: &VitisLinkJob) {
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(job.artifacts_dir.join("timing_summary.rpt"), TIMING_REPORT);
    }

    fn vitis_job(work_dir: &Path, index: usize) -> VitisLinkJob {
        let state = single_kernel(Target::XilinxVitis, "xcu280-fsvh2892-2L-e");
        vitis_job_for(work_dir, index, &state, &MockToolRunner::new(), false)
    }

    fn vitis_job_for(
        work_dir: &Path,
        index: usize,
        state: &WorkState,
        runner: &MockToolRunner,
        versal: bool,
    ) -> VitisLinkJob {
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(crate::testutil::zip_bytes([]));
        let paths = CandidatePaths::new(work_dir, index);
        let LinkPlan::Vitis(job) =
            prepare_candidate(work_dir, &paths, state, runner, &vitis_target(versal))
        else {
            panic!("expected Vitis");
        };
        job
    }

    /// On Versal (VCK190), v++ makes every link an `.xsa` and refuses the
    /// `.xclbin` an Alveo candidate links to ("[v++ 82-4223] Output file type
    /// of .xsa is required"), and sets the kernel clock as `tapa link` does.
    #[test]
    fn a_versal_candidate_links_an_xsa() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = single_kernel(Target::XilinxVitis, "xcvc1902-vsva2197-2MP-e-S");
        let job = vitis_job_for(dir.path(), 0, &state, &MockToolRunner::new(), true);
        let runner = MockToolRunner::new();
        queue_link(&runner, &job);
        run_vitis_link(&runner, &job).expect("exploration link");

        let args = runner.calls()[0].local_args();
        let xsa = job.artifacts_dir.join("Top.xsa");
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--output", xsa.as_str()]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--clock.defaultFreqHz", "300000000"]));
        assert!(!args.iter().any(|arg| arg == "--kernel_frequency"));
    }

    #[test]
    fn vitis_winner_runs_one_full_link_and_publishes_its_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut loser = success(0, 350.0);
        loser.pending_link = Some(Box::new(vitis_job(dir.path(), 0)));
        let mut winner = success(1, 360.0);
        let job = vitis_job(dir.path(), 1);
        let final_xclbin = job.output_xclbin.clone();
        let final_fmax = 1000.0 / (3.333 - 0.4);
        let runner = MockToolRunner::new();
        queue_link(&runner, &job);
        runner.attach_download(final_xclbin.clone(), b"final full xclbin".to_vec());
        winner.pending_link = Some(Box::new(job));
        let outcomes = vec![Ok(loser), Ok(winner)];
        let (_, winner) = run_sweep(dir.path(), outcomes, 3, Ok)
            .expect("winner")
            .finish(&runner, 300, None)
            .expect("winner final link");
        assert_eq!(winner.candidate_index, 1);
        assert!((winner.timing.fmax_mhz - final_fmax).abs() < f64::EPSILON);
        winner.publish_artifacts(dir.path()).expect("publication");
        let calls = runner.calls();
        assert_eq!(calls.len(), 1, "only the winner gets a final link");
        let args = calls[0].local_args();
        assert!(!args.iter().any(|arg| arg == "--to_step"));
        assert!(args
            .windows(2)
            .any(|args| { args[0] == "--output" && args[1] == final_xclbin.as_str() }));
        assert_eq!(
            fs_err::read(dir.path().join("floorplan.xclbin")).expect("published xclbin"),
            b"final full xclbin"
        );
        let metrics = read_json(dir.path().join(IMPLEMENTATION_METRICS));
        assert_eq!(metrics["candidate_index"], 1);
        assert_eq!(metrics["fmax_mhz"], final_fmax);
        assert_ne!(metrics["fmax_mhz"], 360.0);
        let diagnostics = read_diagnostics(dir.path());
        assert_eq!(diagnostics[1]["fmax_mhz"], 360.0);
    }

    #[test]
    fn equal_fmax_prefers_lower_candidate_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plans = vec![Ok((4, 350.0)), Ok((1, 350.0)), Ok((0, 349.0))];
        let run = |(index, fmax)| {
            let mut done = success(index, fmax);
            done.stdout = format!("candidate {index}");
            Ok(done)
        };
        let winner = run_sweep(dir.path(), plans, 3, run).expect("winner");
        assert_eq!(winner.candidate.index, 1);
        let diagnostics = read_diagnostics(dir.path());
        for (position, index) in [4, 1, 0].into_iter().enumerate() {
            assert_eq!(diagnostics[position]["index"], index);
            let log = candidate_root(dir.path(), index).join("vitis.stdout.log");
            assert_eq!(
                fs_err::read_to_string(log).unwrap(),
                format!("candidate {index}")
            );
        }
    }

    #[test]
    fn all_fail_never_invokes_publication() {
        let dir = tempfile::tempdir().expect("tempdir");
        let active = [
            (dir.path().join(FLOORPLAN_XDC), "floorplan"),
            (dir.path().join("tapa.json"), "state"),
            (dir.path().join("rtl/Top.v"), "RTL"),
        ];
        let publish = |version: &str| -> Result<()> {
            for (path, name) in &active {
                fs_err::write(path, format!("{version} {name}"))?;
            }
            Ok(())
        };
        fs_err::create_dir_all(dir.path().join("rtl")).unwrap();
        publish("previous").unwrap();
        let (candidate, mut output) = completed_link(0, 320.0);
        output.timing.as_mut().expect("timing").kernel.wns_ns = -0.125;
        let outcomes = vec![ImplementedCandidate::from_link(
            candidate,
            output,
            Some(Box::new(vitis_job(dir.path(), 0))),
        )];
        let published = std::cell::Cell::new(false);

        let error = run_sweep(dir.path(), outcomes, 3, Ok)
            .and_then(|_| {
                published.set(true);
                publish("new")
            })
            .expect_err("all failures must reject publication");

        assert!(!published.get());
        let message = error.to_string();
        for detail in [
            "candidate_000",
            "WNS -0.125 ns, Fmax 320 MHz",
            "exact logic cap 0.900000000",
            "effective block cap 1.000000000",
        ] {
            assert!(message.contains(detail), "missing {detail} in {message}");
        }
        for (path, name) in active {
            assert_eq!(
                fs_err::read_to_string(path).unwrap(),
                format!("previous {name}")
            );
        }
    }

    #[test]
    fn candidates_use_disjoint_generated_and_tool_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = CandidatePaths::new(dir.path(), 0);
        let second = CandidatePaths::new(dir.path(), 1);

        for (left, right) in [
            (&first.rtl, &second.rtl),
            (&first.package, &second.package),
            (&first.link, &second.link),
        ] {
            assert_ne!(left, right);
            assert!(left.starts_with(&first.root));
            assert!(right.starts_with(&second.root));
        }
        let a = vitis_job(dir.path(), 0);
        let b = vitis_job(dir.path(), 1);
        assert_ne!(a.temp_dir, b.temp_dir);
        for job in [a, b] {
            assert!(job.temp_dir.starts_with(&job.work_dir));
            assert!(!job.temp_dir.starts_with(&job.artifacts_dir));
        }
    }

    fn prepare_candidate(
        work_dir: &Path,
        paths: &CandidatePaths,
        state: &WorkState,
        runner: &dyn ToolRunner,
        target: &PlTarget,
    ) -> LinkPlan {
        paths.create().unwrap();
        let top = &state.graph.top;
        fs_err::write(
            paths.rtl.join(format!("{top}.v")),
            format!("module {top}(input wire ap_clk, input wire [31:0] n); endmodule\n"),
        )
        .unwrap();
        fs_err::write(paths.constraints.join(FLOORPLAN_XDC), "constraints").unwrap();
        let (partition, projected) = crate::aie::split(state).unwrap();
        let (restored, plan) = with_package_state(state.clone(), true, |state| {
            let rtl = TopologyWithRtl::from(projected.as_ref().unwrap_or(&state.graph));
            Implementation {
                runner,
                work_dir,
                state,
                partition: partition.as_ref(),
                rtl: &rtl,
                hdl_inputs: &TaskHdlInputs::new(),
                connectivity: (state.graph.target == Target::XilinxSlash).then_some(b""),
                target,
            }
            .prepare_link(paths, &floorplan())
        })
        .unwrap();
        assert_eq!(&restored, state);
        plan
    }

    #[test]
    fn candidate_controllers_share_only_the_compiled_graph() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let mut state = super::super::tests::mixed_vadd_state();
        state.flow.platform = Some("xilinx_vck5000_gen4x8_qdma_2_202220_1".into());
        let graph = crate::aie::dir(work, "hw");
        let reports = graph.join("Work/reports");
        for (name, contents) in crate::testutil::aie_reports("B_0", 1) {
            let path = graph.join(name);
            fs_err::create_dir_all(path.parent().unwrap()).unwrap();
            fs_err::write(path, contents).unwrap();
        }
        fs_err::write(graph.join("libadf.a"), b"graph").unwrap();
        fs_err::write(
            reports.join("packet_switching_report.json"),
            r#"{"Internal":[
            {"Input":{"Control":"tapa_aie.control_B_0"},"PacketID":[0]},
            {"Output":{"Control":"tapa_aie.control_B_0"},"PacketID":[1]}]}"#,
        )
        .unwrap();

        for index in [0, 1] {
            let runner = MockToolRunner::new();
            runner.push_ok("v++", ToolOutput::default());
            runner.attach_output(b"controller");
            let job = vitis_job_for(work, index, &state, &runner, true);
            let root = crate::aie::dir(&candidate_root(work, index), "pl-control");
            let calls = runner.calls();
            let compile = calls.iter().find(|c| c.program == "v++").unwrap();
            assert_eq!(compile.cwd.as_ref(), Some(&root));
            assert_eq!(compile.env["HOME"], tapa_xilinx::ToolValue::path(&root));
            assert!(!compile.uploads.is_empty());
            assert!(compile.uploads.iter().all(|path| path.starts_with(&root)));
            assert_eq!(
                fs_err::read(job.xo.with_extension("aie_control.xo")).unwrap(),
                b"controller"
            );
        }
    }

    #[test]
    fn mixed_candidate_links_its_own_graph_and_reuses_the_complete_result() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let state = super::super::tests::mixed_vadd_state();
        let graph = crate::aie::dir(work, "hw");
        fs_err::create_dir_all(&graph).unwrap();
        fs_err::write(graph.join("libadf.a"), b"graph").unwrap();
        let runner = MockToolRunner::new();
        let job = vitis_job_for(work, 0, &state, &runner, true);
        let config = job.xo.with_extension("aie.cfg");
        let libadf = job.xo.with_extension("libadf.a");
        assert_eq!(fs_err::read(&libadf).unwrap(), b"graph");
        assert!(fs_err::read_to_string(&config)
            .unwrap()
            .contains("stream_connect=VecAdd.fifo:ai_engine_0.fifo"));
        queue_link(&runner, &job);
        runner.attach_download(job.artifacts_dir.join("VecAdd.xsa"), b"xsa".to_vec());
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(&job.output_xclbin, b"mixed".to_vec());
        let output = run_vitis_link(&runner, &job).unwrap();
        let (candidate, _) = completed_link(0, 300.0);
        let outcome = ImplementedCandidate::from_link(candidate, output, Some(Box::new(job)));
        let (_, winner) = run_sweep(work, vec![outcome], 3, Ok)
            .unwrap()
            .finish(&runner, 300, None)
            .unwrap();
        assert_eq!(fs_err::read(winner.source_bitstream).unwrap(), b"mixed");
        let calls = runner.calls();
        assert_eq!(calls.len(), 3, "one pack, one full link and one package");
        assert!(calls[1].uploads.contains(&libadf));
        assert!(calls[1].uploads.contains(&config));
        assert!(calls[2].uploads.contains(&libadf));
    }

    #[test]
    fn slash_candidate_is_packaged_as_a_k5_zip_not_an_xo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = CandidatePaths::new(dir.path(), 0);
        fs_err::write(dir.path().join("report.yaml"), "candidate: report\n").expect("write report");
        let mut state = single_kernel(Target::XilinxSlash, "xcv80-lsva4737-2MHP-e-S");
        let top = state.graph.tasks.get_mut("Top").unwrap();
        top.ports.push(crate::testutil::port(
            "gmem",
            tapa_ir::ArgCategory::Mmap,
            "int*",
            32,
        ));
        let target = PlTarget {
            backend: PlBackend::Slash {
                platform: tapa_xilinx::find_slash_platform("slash_v80_service").expect("SLASH"),
                slashkit: "slashkit".into(),
                vivado: "vivado".into(),
            },
            target_mhz: 300,
            jobs: 1,
        };
        let LinkPlan::Slash(job) =
            prepare_candidate(dir.path(), &paths, &state, &SlashZipPackRunner, &target)
        else {
            panic!("expected SLASH");
        };
        let package = job.package;

        assert_eq!(package, crate::util::utf8(paths.package.join("Top.zip")));
        assert!(package.is_file());
        assert!(!paths.package.join("Top.xo").exists());
        let mut archive = zip::ZipArchive::new(fs_err::File::open(package).expect("open ZIP"))
            .expect("parse ZIP");
        drop(
            archive
                .by_name("impl/ip/component.xml")
                .expect("impl/ip/component.xml"),
        );
        drop(archive.by_name("hls_data.json").expect("hls_data.json"));
        let mut packed = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("tapa.json").expect("tapa.json"),
            &mut packed,
        )
        .expect("read state");
        assert!(state.floorplan.is_none());
        let width = &mut state.graph.tasks.get_mut("Top").unwrap().ports[1].mmap_addr_width;
        assert_eq!(*width, None);
        *width = Some(tapa_protocol::AXI_ADDR_WIDTH);
        state.floorplan = Some(floorplan());
        assert_eq!(packed, crate::state::work::to_bytes(&state).unwrap());
    }

    #[test]
    fn candidate_batch_starts_from_a_fresh_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stale = candidate_root(dir.path(), 7).join("stale.xclbin");
        fs_err::create_dir_all(stale.parent().expect("parent")).expect("candidate dir");
        fs_err::write(&stale, "stale").expect("stale artifact");

        recreate_candidate_root(dir.path()).expect("fresh root");

        assert!(!stale.exists());
        assert!(dir.path().join(CANDIDATE_ROOT).is_dir());
    }

    #[test]
    fn candidate_workers_are_bounded_by_feasible_work() {
        assert_eq!(candidate_worker_count(8, 3), 3);
        assert_eq!(candidate_worker_count(1, 3), 1);
        assert_eq!(candidate_worker_count(8, 0), 0);
    }

    #[test]
    fn exact_candidate_diagnostics_record_effective_block_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let infeasible = CandidateDiagnostic::infeasible(1, exact_caps(0.8, 0.9));
        let outcomes = vec![
            Ok(success(0, 350.0)),
            Err(infeasible),
            Ok(success(2, 360.0)),
        ];
        let winner = run_sweep(dir.path(), outcomes, 3, Ok).expect("winner");
        assert_eq!(winner.candidate.index, 2);
        assert!(!candidate_root(dir.path(), 1).exists());
        let diagnostics = read_diagnostics(dir.path());
        assert_eq!(diagnostics[2]["index"], 2);
        for (entry, status, logic, block) in [
            (&diagnostics[0], "succeeded", 0.9, 1.0),
            (&diagnostics[1], "infeasible", 0.8, 0.9),
        ] {
            assert_eq!(entry["status"], status);
            assert_eq!(entry["requested_utilization_cap"], logic);
            assert_eq!(entry["effective_block_utilization_cap"], block);
            assert_eq!(entry["multilevel_block_margin_applied"], true);
            assert_eq!(entry["utilization_cap_policy"], "exact");
            assert!(entry.get("xclbin").is_none());
        }
    }

    #[test]
    fn relaxing_candidate_metrics_name_requested_and_realized_utilization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_timing = dir.path().join("candidate.rpt");
        fs_err::write(&source_timing, "timing").expect("write timing");
        let source_bitstream = dir.path().join("candidate.vbin");
        fs_err::write(&source_bitstream, "vbin").expect("write bitstream");
        let mut winner = success(0, 350.0);
        winner.candidate.caps = CandidateCaps::Relaxing(0.7);
        winner.candidate.realized_max_utilization = 0.82;
        winner.timing.report = crate::util::utf8(source_timing);
        winner.bitstream = crate::util::utf8(source_bitstream);
        let (_, winner) = winner
            .finish(&SlashZipPackRunner, 300, None)
            .expect("winner");

        winner
            .publish_artifacts(dir.path())
            .expect("publish metrics");
        let metrics = read_json(dir.path().join(IMPLEMENTATION_METRICS));

        assert_eq!(metrics["requested_utilization_cap"], 0.7);
        assert!(metrics["effective_block_utilization_cap"].is_null());
        assert_eq!(metrics["multilevel_block_margin_applied"], false);
        assert_eq!(metrics["utilization_cap_policy"], "relaxing");
        assert_eq!(metrics["realized_max_utilization"], 0.82);
        assert!(metrics.get("usage_limit").is_none());
        assert!(metrics.get("max_utilization").is_none());
        assert!(metrics.get("xclbin").is_none());
        assert_eq!(metrics["timing_report"], IMPLEMENTATION_TIMING_REPORT);
    }

    #[test]
    fn realized_utilization_uses_the_most_constrained_resource() {
        let mut floorplan = floorplan();
        floorplan.slot_usage.insert(
            (0, 0),
            Area {
                lut: 110_400,
                ff: 110_400,
                ..Area::default()
            },
        );
        let realized = realized_max_utilization(&floorplan).expect("valid utilization");

        assert!((realized - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn implementation_target_dispatches_by_flow_and_validates_platform_and_clock() {
        let mut top = top_task(TaskLevel::Lower);
        top.self_area = Some(Area {
            lut: 1,
            ..Area::default()
        });
        let mut state = state_with_top(Target::XilinxVitis, top);
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".to_string());
        state.flow.platform = Some("xilinx_u280_test".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        let args = super::super::tests::test_args();
        let target = validate_target(&state, &args).expect("valid target");
        assert!(
            matches!(target.backend, PlBackend::Vitis{ref platform,ref vpp,..} if platform=="xilinx_u280_test" && vpp=="v++")
        );
        assert_eq!(target.target_mhz, 300);

        for platform in ["", "/opt/xilinx/platform", "platform.xpfm"] {
            state.flow.platform = Some(platform.to_string());
            validate_target(&state, &args).expect_err("platform path must fail");
        }

        state.flow.platform = Some("xilinx_u280_test".to_string());
        // A non-numeric period is no longer representable; zero is the one
        // unusable value the typed field still admits.
        state.flow.clock_period = Some(ClockPeriod::ZERO);
        validate_target(&state, &args).expect_err("invalid clock must fail");
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));

        state.flow.part_num = Some("xcv80-lsva4737-2MHP-e-S".to_string());
        state.flow.platform = Some("slash_v80_service".to_string());
        let target = validate_target(&state, &args).expect("Vitis implementation accepts V80");
        assert!(
            matches!(target.backend, PlBackend::Vitis{ref platform,..} if platform=="slash_v80_service")
        );
        assert_eq!(target.target_mhz, 300);

        state.flow.part_num = Some("xcvc1902-vsva2197-2MP-e-S".to_string());
        state.flow.platform = Some("xilinx_vck190_base_202410_1".to_string());
        let target = validate_target(&state, &args).expect("Vitis implementation accepts Versal");
        assert!(matches!(target.backend, PlBackend::Vitis { .. }));

        state.graph.target = Target::XilinxSlash;
        state.flow.part_num = Some("xcv80-lsva4737-2MHP-e-S".to_string());
        state.flow.platform = Some("slash_v80_service".to_string());
        let args = super::super::FloorplanArgs {
            programs: crate::steps::link::ToolPrograms {
                slashkit: Some("slash-custom".to_string()),
                vivado: Some("vivado-custom".to_string()),
                vpp: None,
            },
            ..args
        };
        let target = validate_target(&state, &args).expect("SLASH implementation target");
        let PlBackend::Slash {
            platform,
            slashkit,
            vivado,
        } = target.backend
        else {
            panic!("expected SLASH")
        };
        assert_eq!((&*slashkit, &*vivado), ("slash-custom", "vivado-custom"));
        assert_eq!(platform.name, "slash_v80_service");
        assert_eq!(target.target_mhz, 300);
        state.flow.platform = Some("slash_v80_compute".into());
        let target = validate_target(&state, &args).expect("compute DSE target");
        assert!(
            matches!(target.backend, PlBackend::Slash{platform,..} if platform.name=="slash_v80_compute")
        );
        assert_eq!(target.target_mhz, 300);
    }
}
