//! Isolated implementation and frequency selection for floorplan candidates.

use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::Serialize;
use tapa_floorplan::device::select::select_device;
use tapa_floorplan::ExactDseResourceCaps;
use tapa_ir::transforms::FlatProjection;
use tapa_ir::{FloorplanResult, Target, WorkState};
use tapa_xilinx::{
    run_vitis_link, target_frequency_mhz, KernelTiming, LinkOutput, ToolRunner, VitisLinkJob,
    VitisLinkMode,
};

use crate::error::{CliError, Result};
use crate::state::json;
use crate::steps::pack::vitis_packaging::{package_prepared_slash_zip, package_prepared_vitis_rtl};
use crate::steps::synth::rtl_codegen::{emit_prepared_rtl_tree, prepare_rtl_state, TaskHdlInputs};

use super::{FLOORPLAN_CONNECTIVITY, FLOORPLAN_XDC};

pub(super) const IMPLEMENTATION_TIMING_REPORT: &str = "floorplan-timing.rpt";
pub(super) const IMPLEMENTATION_METRICS: &str = "floorplan-metrics.json";
const IMPLEMENTATION_BITSTREAM: &str = "floorplan.vbin";

const CANDIDATE_ROOT: &str = "dse";
const CANDIDATE_DIAGNOSTICS: &str = "candidates.json";
const CANDIDATE_DIAGNOSTIC: &str = "candidate.json";

/// The utilization limits one candidate was planned under, in the shape the
/// diagnostics publish them.
///
/// `effective_block_utilization_cap` is absent exactly on the relaxing
/// (non-DSE) path, whose single cap is a starting point the planner may raise
/// rather than a per-resource limit it was held to — so the policy and the
/// presence of a block cap are one fact, and [`CandidateCaps::relaxing`] and
/// [`CandidateCaps::exact`] are the only ways to state it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct CandidateCaps {
    pub requested_utilization_cap: f64,
    pub effective_block_utilization_cap: Option<f64>,
    pub multilevel_block_margin_applied: bool,
    pub utilization_cap_policy: UtilizationCapPolicy,
}

impl CandidateCaps {
    /// A cap the planner may raise when it proves infeasible.
    pub(super) fn relaxing(requested_utilization_cap: f64) -> Self {
        Self {
            requested_utilization_cap,
            effective_block_utilization_cap: None,
            multilevel_block_margin_applied: false,
            utilization_cap_policy: UtilizationCapPolicy::Relaxing,
        }
    }

    /// The exact per-resource limits an exact-cap plan was held to.
    pub(super) fn exact(caps: ExactDseResourceCaps) -> Self {
        Self {
            requested_utilization_cap: caps.logic_utilization_cap,
            effective_block_utilization_cap: Some(caps.effective_block_utilization_cap),
            multilevel_block_margin_applied: caps.multilevel_block_margin_applied,
            utilization_cap_policy: UtilizationCapPolicy::Exact,
        }
    }

    fn summary(self, precision: usize) -> String {
        let label = self.utilization_cap_policy.label();
        let logic_cap = self.requested_utilization_cap;
        let Some(block_cap) = self.effective_block_utilization_cap else {
            return format!("{label} logic cap {logic_cap:.precision$}");
        };
        let margin = if self.multilevel_block_margin_applied {
            ", multilevel block margin applied"
        } else {
            ""
        };
        format!(
            "{label} logic cap {logic_cap:.precision$}, \
             effective block cap {block_cap:.precision$}{margin}",
        )
    }
}

/// One exact plan ready for isolated RTL generation and implementation.
#[derive(Debug, Clone)]
pub(super) struct PlannedCandidate {
    pub index: usize,
    pub caps: CandidateCaps,
    pub realized_max_utilization: f64,
    pub floorplan: FloorplanResult,
}

/// Whether the planner may raise a requested cap when it is infeasible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UtilizationCapPolicy {
    Relaxing,
    Exact,
}

impl UtilizationCapPolicy {
    const fn label(self) -> &'static str {
        match self {
            Self::Relaxing => "relaxing",
            Self::Exact => "exact",
        }
    }
}

/// A planning rejection retained in the deterministic diagnostic sequence.
#[derive(Debug, Clone, Copy)]
pub(super) struct InfeasibleCandidate {
    pub index: usize,
    pub caps: CandidateCaps,
}

/// Inputs validated once before any solver or implementation process starts.
#[derive(Debug, Clone)]
pub(super) struct ImplementationTarget {
    platform: String,
    target_mhz: u32,
    vivado_threads: u32,
    slashkit: String,
    vivado: String,
    vpp: String,
    flow: Target,
    /// A Vitis platform on Versal, whose link makes an `.xsa`.
    versal: bool,
}

impl ImplementationTarget {
    pub(super) const fn target_mhz(&self) -> u32 {
        self.target_mhz
    }
}

/// Validate the implementation-only parts of the persisted synthesis target.
pub(super) fn validate_target(
    state: &WorkState,
    args: &super::FloorplanArgs,
) -> Result<ImplementationTarget> {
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
    let shell = if flow == Target::XilinxSlash {
        Some(crate::steps::link::slash_platform(state)?.shell)
    } else {
        None
    };
    tapa_floorplan::device::select_device_with_shell(part_num, shell)
        .map_err(|error| CliError::Floorplan(error.to_string()))?;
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
    let target_mhz = target_frequency_mhz(clock_period.nanoseconds())
        .map_err(|error| CliError::InvalidArg(error.to_string()))?;

    let (slashkit, vivado, vpp) = if flow == Target::XilinxSlash {
        let (slashkit, vivado) = args.programs.slash()?;
        (slashkit, vivado, String::new())
    } else {
        (String::new(), String::new(), args.programs.vitis()?)
    };
    let versal = flow == Target::XilinxVitis && crate::steps::link::platform_is_versal(platform)?;

    Ok(ImplementationTarget {
        platform: platform.to_string(),
        target_mhz,
        vivado_threads: args.vivado_threads,
        slashkit,
        vivado,
        vpp,
        flow,
        versal,
    })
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

/// Implement candidates in a bounded pool, then invoke `publish` exactly once
/// for the highest-frequency success. The callback is never invoked when all
/// candidates fail.
#[allow(
    clippy::too_many_arguments,
    reason = "candidate execution needs the immutable design, generated-input, target, and publication boundaries explicitly"
)]
pub(super) fn implement_and_publish(
    runner: &dyn ToolRunner,
    work_dir: &Path,
    state: &WorkState,
    projection: &FlatProjection,
    hdl_inputs: &TaskHdlInputs,
    connectivity: Option<&[u8]>,
    target: &ImplementationTarget,
    candidates: Vec<PlannedCandidate>,
    infeasible: &[InfeasibleCandidate],
    jobs: usize,
    publish: impl FnOnce(&ImplementationWinner) -> Result<()>,
) -> Result<()> {
    let worker_count = candidate_worker_count(jobs, candidates.len());
    recreate_candidate_root(work_dir)?;

    log::info!(
        "floorplan implementation: {} feasible and {} infeasible candidate(s), {} worker(s)",
        candidates.len(),
        infeasible.len(),
        worker_count,
    );
    let run = |candidate: PlannedCandidate| {
        implement_one(
            runner,
            work_dir,
            state,
            projection,
            hdl_inputs,
            connectivity,
            target,
            candidate,
        )
    };
    let outcomes = match worker_count {
        0 => Vec::new(),
        1 => candidates.into_iter().map(run).collect(),
        _ => crate::util::run_in_pool(
            worker_count,
            "DSE implementation",
            CliError::Floorplan,
            || candidates.into_par_iter().map(run).collect::<Vec<_>>(),
        )?,
    };

    persist_diagnostics(work_dir, &outcomes, infeasible)?;
    finish_with_winner(outcomes, infeasible, runner, publish)
}

fn candidate_worker_count(requested_jobs: usize, candidate_count: usize) -> usize {
    requested_jobs.min(candidate_count)
}

#[allow(
    clippy::too_many_arguments,
    reason = "the per-candidate boundary keeps every filesystem and tool input explicit"
)]
fn implement_one(
    runner: &dyn ToolRunner,
    work_dir: &Path,
    state: &WorkState,
    projection: &FlatProjection,
    hdl_inputs: &TaskHdlInputs,
    connectivity: Option<&[u8]>,
    target: &ImplementationTarget,
    candidate: PlannedCandidate,
) -> CandidateOutcome {
    let outcome = match try_implement_one(
        runner,
        work_dir,
        state,
        projection,
        hdl_inputs,
        connectivity,
        target,
        &candidate,
    ) {
        Ok((output, vitis_job)) => {
            ImplementationWinner::from_link(candidate, output, target.flow, vitis_job)
        }
        Err(error) => CandidateOutcome::Failure {
            candidate,
            error: error.to_string(),
        },
    };
    match &outcome {
        CandidateOutcome::Success(success) => log::info!(
            "floorplan candidate_{:03}: implementation completed at {:.3} MHz",
            success.candidate.index,
            success.timing.fmax_mhz,
        ),
        CandidateOutcome::Failure { candidate, .. } => log::warn!(
            "floorplan candidate_{:03}: implementation failed; diagnostics will be stored in {}",
            candidate.index,
            candidate_root(work_dir, candidate.index).display(),
        ),
    }
    outcome
}

#[allow(
    clippy::too_many_arguments,
    reason = "the per-candidate boundary keeps every filesystem and tool input explicit"
)]
fn try_implement_one(
    runner: &dyn ToolRunner,
    work_dir: &Path,
    state: &WorkState,
    projection: &FlatProjection,
    hdl_inputs: &TaskHdlInputs,
    connectivity: Option<&[u8]>,
    target: &ImplementationTarget,
    candidate: &PlannedCandidate,
) -> Result<(LinkOutput, Option<Box<VitisLinkJob>>)> {
    let paths = CandidatePaths::new(work_dir, candidate.index, &projection.flat.top);
    paths.recreate()?;

    log::info!(
        "floorplan candidate_{:03} [1/3]: preparing RTL ({}, realized max utilization {:.3})",
        candidate.index,
        candidate.caps.summary(3),
        candidate.realized_max_utilization,
    );
    let mut rtl_state = prepare_rtl_state(&state.graph, hdl_inputs, Some(projection))?;
    rtl_state.floorplan = Some(candidate.floorplan.clone());
    emit_prepared_rtl_tree(&paths.root, &mut rtl_state, hdl_inputs)?;

    let xdc = tapa_floorplan::render_xdc(&candidate.floorplan)
        .map_err(|error| CliError::Floorplan(error.to_string()))?;
    json::write_bytes_atomic(&paths.constraints, FLOORPLAN_XDC, xdc.as_bytes())?;
    if let Some(bytes) = connectivity {
        json::write_bytes_atomic(&paths.constraints, FLOORPLAN_CONNECTIVITY, bytes)?;
    }

    let mut candidate_state = state.clone();
    candidate_state.floorplan = Some(candidate.floorplan.clone());
    let package = package_candidate(runner, &candidate_state, &paths, work_dir, target.flow)?;

    if target.flow == Target::XilinxSlash {
        log::info!(
            "floorplan candidate_{:03} [3/3]: running SLASH implementation for {}",
            candidate.index,
            target.platform,
        );
        connectivity.ok_or_else(|| {
            CliError::InvalidArg(
                "V80 SLASH implementation requires floorplan connectivity".to_string(),
            )
        })?;
        let output = tapa_xilinx::tools::slash::link(
            runner,
            &tapa_xilinx::tools::slash::SlashLinkJob {
                platform: crate::steps::link::slash_platform(&candidate_state)?,
                package,
                config: crate::util::utf8(paths.constraints.join(FLOORPLAN_CONNECTIVITY)),
                output: crate::util::utf8(paths.vbin.clone()),
                work_dir: crate::util::utf8(paths.link.clone()),
                slashkit: target.slashkit.clone(),
                vivado: target.vivado.clone(),
                jobs: target.vivado_threads,
                target_mhz: target.target_mhz,
                floorplan_xdc: Some(crate::util::utf8(paths.constraints.join(FLOORPLAN_XDC))),
                mode: tapa_xilinx::tools::slash::SlashLinkMode::Hardware,
            },
        )?;
        return Ok((output, None));
    }

    log::info!(
        "floorplan candidate_{:03} [3/3]: running Vitis implementation",
        candidate.index,
    );
    let job = vitis_candidate_job(
        &projection.flat.top,
        package,
        target,
        &paths,
        connectivity.is_some(),
    );
    let output = run_vitis_link(runner, &job)?;
    Ok((output, Some(Box::new(job))))
}

/// The exploration link of one Vitis candidate: up to post-route timing, in
/// the candidate's own directories. A Versal platform links to an `.xsa`, as
/// `tapa link` does there; v++ refuses an `.xclbin` output ("[v++ 82-4223]
/// Output file type of .xsa is required").
fn vitis_candidate_job(
    top: &str,
    package: camino::Utf8PathBuf,
    target: &ImplementationTarget,
    paths: &CandidatePaths,
    connectivity: bool,
) -> VitisLinkJob {
    VitisLinkJob::builder()
        .kernel_name(top.to_string())
        .xo(package)
        .platform(target.platform.clone())
        .target_mhz(target.target_mhz)
        .vivado_threads(target.vivado_threads)
        .vpp(target.vpp.clone())
        .versal(target.versal)
        .mode(VitisLinkMode::PostRouteTiming)
        .work_dir(crate::util::utf8(&paths.link))
        .artifacts_dir(crate::util::utf8(&paths.artifacts))
        .output_xclbin(crate::util::utf8(&paths.xclbin))
        .report_dir(crate::util::utf8(&paths.reports))
        .log_dir(crate::util::utf8(&paths.logs))
        .temp_dir(crate::util::utf8(&paths.temp))
        .floorplan_xdc(Some(crate::util::utf8(
            paths.constraints.join(FLOORPLAN_XDC),
        )))
        .connectivity_config(
            connectivity.then(|| crate::util::utf8(paths.constraints.join(FLOORPLAN_CONNECTIVITY))),
        )
        .build()
}

fn package_candidate(
    runner: &dyn ToolRunner,
    state: &WorkState,
    paths: &CandidatePaths,
    report_work_dir: &Path,
    flow: Target,
) -> Result<camino::Utf8PathBuf> {
    match flow {
        Target::XilinxVitis => {
            log::info!("floorplan candidate [2/3]: packaging XO with Vivado");
            let partition = crate::aie::partition(state)?;
            package_prepared_vitis_rtl(
                runner,
                state,
                partition.as_ref(),
                &paths.rtl,
                &paths.xo,
                None,
            )
        }
        Target::XilinxSlash => {
            log::info!("floorplan candidate [2/3]: packaging SLASH ZIP with Vivado");
            package_prepared_slash_zip(runner, state, &paths.rtl, &paths.zip, report_work_dir)
        }
        Target::XilinxHls => Err(CliError::InvalidArg(
            "floorplan implementation has no Xilinx HLS link backend".into(),
        )),
    }
}

#[derive(Debug)]
enum CandidateOutcome {
    Success(ImplementationWinner),
    Failure {
        candidate: PlannedCandidate,
        error: String,
    },
}

/// Winning plan and its implementation artifacts.
#[derive(Debug)]
pub(super) struct ImplementationWinner {
    candidate: PlannedCandidate,
    output: LinkOutput,
    /// The completed post-route job, retained so only the winner is rerun in
    /// full mode. SLASH winners already ran their complete hardware flow.
    vitis_job: Option<Box<VitisLinkJob>>,
    /// Exploration timing drives ranking; the final Vitis link replaces it
    /// before artifact and metrics publication.
    timing: KernelTiming,
}

impl ImplementationWinner {
    /// Accept one completed implementation into DSE, or explain why it cannot
    /// rank: concrete hardware timing with finite Fmax is required, and setup
    /// timing must be met except for SLASH, which ranks by Fmax alone.
    fn from_link(
        candidate: PlannedCandidate,
        output: LinkOutput,
        flow: Target,
        vitis_job: Option<Box<VitisLinkJob>>,
    ) -> CandidateOutcome {
        let error = match output.hardware_timing() {
            Ok(timing) if !timing.fmax_mhz.is_finite() => format!(
                "implementation reported non-finite Fmax `{}` MHz",
                timing.fmax_mhz
            ),
            Ok(timing) if flow == Target::XilinxSlash || timing.wns_ns >= 0.0 => {
                return CandidateOutcome::Success(Self {
                    timing: *timing,
                    candidate,
                    output,
                    vitis_job,
                });
            }
            Ok(timing) => format!(
                "Vitis candidate missed setup timing (WNS {} ns, Fmax {} MHz)",
                timing.wns_ns, timing.fmax_mhz
            ),
            Err(error) => error.to_string(),
        };
        CandidateOutcome::Failure { candidate, error }
    }

    pub(super) fn floorplan(&self) -> &FloorplanResult {
        &self.candidate.floorplan
    }

    /// Complete only the selected Vitis candidate, reusing its prepared XO,
    /// constraints, connectivity, and tool paths. Candidate selection and its
    /// persisted diagnostics deliberately remain based on exploration timing.
    fn run_final_vitis_link(mut self, runner: &dyn ToolRunner) -> Result<Self> {
        let Some(job) = self.vitis_job.as_mut() else {
            return Ok(self);
        };
        job.mode = VitisLinkMode::Full;
        log::info!(
            "floorplan candidate_{:03}: running final full Vitis link",
            self.candidate.index,
        );
        let output = run_vitis_link(runner, job)?;
        self.timing = *output.hardware_timing()?;
        self.output = output;
        Ok(self)
    }

    pub(super) fn publish_artifacts(&self, work_dir: &Path, target_mhz: u32) -> Result<()> {
        atomic_copy(
            self.output.hardware_timing_report()?,
            &work_dir.join(IMPLEMENTATION_TIMING_REPORT),
        )?;
        let bitstream_name = if self.output.bitstream.extension() == Some("xclbin") {
            "floorplan.xclbin"
        } else {
            IMPLEMENTATION_BITSTREAM
        };
        atomic_copy(&self.output.bitstream, &work_dir.join(bitstream_name))?;
        let metrics = WinnerMetrics {
            candidate_index: self.candidate.index,
            caps: self.candidate.caps,
            realized_max_utilization: self.candidate.realized_max_utilization,
            target_mhz,
            reported_target_period_ns: self.timing.reported_target_period_ns,
            reported_target_mhz: self.timing.reported_target_mhz,
            wns_ns: self.timing.wns_ns,
            achieved_period_ns: self.timing.achieved_period_ns,
            fmax_mhz: self.timing.fmax_mhz,
            timing_closed: self.timing.wns_ns >= 0.0,
            timing_report: IMPLEMENTATION_TIMING_REPORT,
        };
        write_json(work_dir, IMPLEMENTATION_METRICS, &metrics)
    }

    pub(super) fn log_selection(&self, work_dir: &Path) {
        log::info!(
            "selected floorplan candidate_{:03}: {}, realized max utilization {:.3}, achieved Fmax {:.3} MHz; metrics at {}",
            self.candidate.index,
            self.candidate.caps.summary(3),
            self.candidate.realized_max_utilization,
            self.timing.fmax_mhz,
            work_dir.join(IMPLEMENTATION_METRICS).display(),
        );
    }
}

fn finish_with_winner(
    mut outcomes: Vec<CandidateOutcome>,
    infeasible: &[InfeasibleCandidate],
    runner: &dyn ToolRunner,
    publish: impl FnOnce(&ImplementationWinner) -> Result<()>,
) -> Result<()> {
    let winner = winner_index(&outcomes).ok_or_else(|| all_failed_error(&outcomes, infeasible))?;
    let CandidateOutcome::Success(winner) = outcomes.swap_remove(winner) else {
        unreachable!("winner selection only returns successful candidates")
    };
    let winner = winner.run_final_vitis_link(runner)?;
    publish(&winner)
}

fn winner_index(outcomes: &[CandidateOutcome]) -> Option<usize> {
    outcomes
        .iter()
        .enumerate()
        .filter_map(|(position, outcome)| match outcome {
            CandidateOutcome::Success(success) => Some((position, success)),
            CandidateOutcome::Failure { .. } => None,
        })
        .max_by(|(_, left), (_, right)| {
            left.timing
                .fmax_mhz
                .total_cmp(&right.timing.fmax_mhz)
                .then(right.candidate.index.cmp(&left.candidate.index))
        })
        .map(|(position, _)| position)
}

fn all_failed_error(outcomes: &[CandidateOutcome], infeasible: &[InfeasibleCandidate]) -> CliError {
    let mut failures = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            CandidateOutcome::Success(_) => None,
            CandidateOutcome::Failure { candidate, error } => Some((
                candidate.index,
                format!(
                    "candidate_{:03} ({}): {error}",
                    candidate.index,
                    candidate.caps.summary(9),
                ),
            )),
        })
        .chain(infeasible.iter().map(|candidate| {
            (
                candidate.index,
                format!(
                    "candidate_{:03} ({}): exact planning infeasible",
                    candidate.index,
                    candidate.caps.summary(9),
                ),
            )
        }))
        .collect::<Vec<_>>();
    failures.sort_by_key(|(index, _)| *index);
    let details = failures
        .into_iter()
        .map(|(_, message)| message)
        .collect::<Vec<_>>()
        .join("; ");
    CliError::Floorplan(if details.is_empty() {
        "no floorplan candidates were available for implementation".to_string()
    } else {
        format!("no floorplan candidate completed implementation: {details}")
    })
}

fn persist_diagnostics(
    work_dir: &Path,
    outcomes: &[CandidateOutcome],
    infeasible: &[InfeasibleCandidate],
) -> Result<()> {
    let dse_root = work_dir.join(CANDIDATE_ROOT);
    fs_err::create_dir_all(&dse_root)?;
    let mut diagnostics = outcomes
        .iter()
        .map(CandidateDiagnostic::from_outcome)
        .chain(infeasible.iter().map(CandidateDiagnostic::from_infeasible))
        .collect::<Vec<_>>();
    diagnostics.sort_by_key(|diagnostic| diagnostic.index);

    for diagnostic in diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.status != CandidateStatus::Infeasible)
    {
        let candidate_root = candidate_root(work_dir, diagnostic.index);
        fs_err::create_dir_all(&candidate_root)?;
        write_json(&candidate_root, CANDIDATE_DIAGNOSTIC, diagnostic)?;
        if let Some(CandidateOutcome::Success(success)) = outcomes
            .iter()
            .find(|outcome| outcome.candidate().index == diagnostic.index)
        {
            json::write_bytes_atomic(
                &candidate_root,
                "vitis.stdout.log",
                success.output.stdout.as_bytes(),
            )?;
            json::write_bytes_atomic(
                &candidate_root,
                "vitis.stderr.log",
                success.output.stderr.as_bytes(),
            )?;
        }
    }
    write_json(&dse_root, CANDIDATE_DIAGNOSTICS, &diagnostics)
}

impl CandidateOutcome {
    fn candidate(&self) -> &PlannedCandidate {
        match self {
            Self::Success(success) => &success.candidate,
            Self::Failure { candidate, .. } => candidate,
        }
    }
}

fn write_json(root: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    json::write_bytes_atomic(root, name, &bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CandidateStatus {
    Succeeded,
    Failed,
    Infeasible,
}

#[derive(Debug, Serialize)]
struct CandidateDiagnostic {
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
    fn from_outcome(outcome: &CandidateOutcome) -> Self {
        match outcome {
            CandidateOutcome::Success(success) => Self {
                index: success.candidate.index,
                caps: success.candidate.caps,
                realized_max_utilization: Some(success.candidate.realized_max_utilization),
                status: CandidateStatus::Succeeded,
                fmax_mhz: Some(success.timing.fmax_mhz),
                achieved_period_ns: Some(success.timing.achieved_period_ns),
                timing_closed: Some(success.timing.wns_ns >= 0.0),
                error: None,
            },
            CandidateOutcome::Failure { candidate, error } => Self {
                index: candidate.index,
                caps: candidate.caps,
                realized_max_utilization: Some(candidate.realized_max_utilization),
                status: CandidateStatus::Failed,
                fmax_mhz: None,
                achieved_period_ns: None,
                timing_closed: None,
                error: Some(error.clone()),
            },
        }
    }

    fn from_infeasible(candidate: &InfeasibleCandidate) -> Self {
        Self {
            index: candidate.index,
            caps: candidate.caps,
            realized_max_utilization: None,
            status: CandidateStatus::Infeasible,
            fmax_mhz: None,
            achieved_period_ns: None,
            timing_closed: None,
            error: Some("exact planning infeasible".to_string()),
        }
    }
}

#[derive(Debug, Serialize)]
struct WinnerMetrics<'a> {
    candidate_index: usize,
    #[serde(flatten)]
    caps: CandidateCaps,
    realized_max_utilization: f64,
    target_mhz: u32,
    reported_target_period_ns: f64,
    reported_target_mhz: f64,
    wns_ns: f64,
    achieved_period_ns: f64,
    fmax_mhz: f64,
    timing_closed: bool,
    timing_report: &'a str,
}

#[derive(Debug)]
struct CandidatePaths {
    root: PathBuf,
    rtl: PathBuf,
    package: PathBuf,
    xo: PathBuf,
    zip: PathBuf,
    constraints: PathBuf,
    link: PathBuf,
    artifacts: PathBuf,
    xclbin: PathBuf,
    vbin: PathBuf,
    reports: PathBuf,
    logs: PathBuf,
    temp: PathBuf,
}

impl CandidatePaths {
    fn new(work_dir: &Path, index: usize, top: &str) -> Self {
        let root = candidate_root(work_dir, index);
        let rtl = root.join("rtl");
        let package = root.join("package");
        let constraints = root.join("constraints");
        let link = root.join("link");
        let artifacts = link.join("artifacts");
        Self {
            xo: package.join(format!("{top}.xo")),
            zip: package.join(format!("{top}.zip")),
            xclbin: artifacts.join(format!("{top}.xclbin")),
            vbin: artifacts.join(format!("{top}.vbin")),
            reports: artifacts.join("reports"),
            logs: artifacts.join("logs"),
            temp: link.join("vitis.tmp"),
            root,
            rtl,
            package,
            constraints,
            link,
            artifacts,
        }
    }

    fn recreate(&self) -> Result<()> {
        recreate_dir(&self.root)?;
        for directory in [
            &self.rtl,
            &self.package,
            &self.constraints,
            &self.link,
            &self.artifacts,
            &self.reports,
            &self.logs,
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

/// Remove `dir` when it exists, then recreate it empty.
fn recreate_dir(dir: &Path) -> Result<()> {
    match fs_err::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs_err::create_dir_all(dir)?;
    Ok(())
}

fn recreate_candidate_root(work_dir: &Path) -> Result<()> {
    recreate_dir(&work_dir.join(CANDIDATE_ROOT))
}

fn atomic_copy(source: impl AsRef<Path>, destination: &Path) -> Result<()> {
    let parent = destination.parent().ok_or_else(|| {
        CliError::Floorplan(format!(
            "implementation artifact `{}` has no parent directory",
            destination.display()
        ))
    })?;
    fs_err::create_dir_all(parent)?;
    let mut temporary = json::staging_file_in(parent)?;
    let mut input = fs_err::File::open(source.as_ref())?;
    std::io::copy(&mut input, temporary.as_file_mut())?;
    temporary.as_file_mut().sync_all()?;
    fs_err::rename(temporary.path(), destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapa_ir::ClockPeriod;
    use tapa_xilinx::{MockToolRunner, ToolInvocation, ToolOutput};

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

    fn exact_caps(logic: f64, block: f64) -> CandidateCaps {
        CandidateCaps::exact(ExactDseResourceCaps {
            logic_utilization_cap: logic,
            effective_block_utilization_cap: block,
            multilevel_block_margin_applied: true,
        })
    }

    fn floorplan() -> FloorplanResult {
        FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: std::collections::BTreeMap::new(),
            routes: Vec::new(),
            slot_usage: std::collections::BTreeMap::new(),
        }
    }

    fn success(index: usize, fmax_mhz: f64) -> CandidateOutcome {
        let timing = KernelTiming {
            reported_target_period_ns: 3.0,
            reported_target_mhz: 333.0,
            wns_ns: 0.0,
            achieved_period_ns: 1000.0 / fmax_mhz,
            fmax_mhz,
        };
        CandidateOutcome::Success(ImplementationWinner {
            candidate: PlannedCandidate {
                index,
                caps: exact_caps(0.9, 1.0),
                realized_max_utilization: 0.8,
                floorplan: floorplan(),
            },
            output: LinkOutput {
                bitstream: format!("candidate_{index:03}.vbin").into(),
                requested_mhz: 333,
                recorded_mhz: 333.0,
                timing_report: Some(format!("candidate_{index:03}.rpt").into()),
                timing: Some(timing),
                stdout: String::new(),
                stderr: String::new(),
            },
            vitis_job: None,
            timing,
        })
    }

    fn vitis_target(versal: bool) -> ImplementationTarget {
        ImplementationTarget {
            platform: "xilinx_test_platform".to_string(),
            target_mhz: 300,
            vivado_threads: 2,
            slashkit: String::new(),
            vivado: String::new(),
            vpp: "v++".to_string(),
            flow: Target::XilinxVitis,
            versal,
        }
    }

    fn vitis_job(work_dir: &Path, index: usize) -> VitisLinkJob {
        vitis_job_for(work_dir, index, &vitis_target(false))
    }

    fn vitis_job_for(work_dir: &Path, index: usize, target: &ImplementationTarget) -> VitisLinkJob {
        let paths = CandidatePaths::new(work_dir, index, "Top");
        paths.recreate().expect("candidate directories");
        fs_err::write(&paths.xo, "prepared XO").expect("write prepared XO");
        fs_err::write(paths.constraints.join(FLOORPLAN_XDC), "constraints")
            .expect("write constraints");
        vitis_candidate_job("Top", crate::util::utf8(&paths.xo), target, &paths, false)
    }

    /// On Versal (VCK190), v++ makes every link an `.xsa` and refuses the
    /// `.xclbin` an Alveo candidate links to ("[v++ 82-4223] Output file type
    /// of .xsa is required"), and sets the kernel clock as `tapa link` does.
    #[test]
    fn a_versal_candidate_links_an_xsa() {
        let dir = tempfile::tempdir().expect("tempdir");
        let job = vitis_job_for(dir.path(), 0, &vitis_target(true));
        let paths = CandidatePaths::new(dir.path(), 0, "Top");
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(
            crate::util::utf8(paths.artifacts.join("timing_summary.rpt")),
            b"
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

"
            .to_vec(),
        );
        run_vitis_link(&runner, &job).expect("exploration link");

        let args = runner.calls()[0].local_args();
        let xsa = crate::util::utf8(paths.artifacts.join("Top.xsa"));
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
        let CandidateOutcome::Success(mut loser) = success(0, 350.0) else {
            unreachable!("success helper returns a winner")
        };
        loser.vitis_job = Some(Box::new(vitis_job(dir.path(), 0)));
        let CandidateOutcome::Success(mut winner) = success(1, 360.0) else {
            unreachable!("success helper returns a winner")
        };
        winner.vitis_job = Some(Box::new(vitis_job(dir.path(), 1)));
        let final_paths = CandidatePaths::new(dir.path(), 1, "Top");
        let final_fmax = 1000.0 / (3.333 - 0.4);
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(
            crate::util::utf8(&final_paths.xclbin),
            b"final full xclbin".to_vec(),
        );
        runner.attach_download(
            crate::util::utf8(final_paths.artifacts.join("timing_summary.rpt")),
            b"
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

"
            .to_vec(),
        );
        let published = std::cell::Cell::new(false);

        let outcomes = vec![
            CandidateOutcome::Success(loser),
            CandidateOutcome::Success(winner),
        ];
        persist_diagnostics(dir.path(), &outcomes, &[]).expect("exploration diagnostics");
        finish_with_winner(outcomes, &[], &runner, |winner| {
            published.set(true);
            assert_eq!(winner.candidate.index, 1);
            assert!((winner.timing.fmax_mhz - final_fmax).abs() < f64::EPSILON);
            winner.publish_artifacts(dir.path(), 300)
        })
        .expect("winner final link and publication");

        assert!(published.get());
        let calls = runner.calls();
        assert_eq!(calls.len(), 1, "only the winner gets a final link");
        let args = calls[0].local_args();
        let final_xclbin = crate::util::utf8(&final_paths.xclbin).to_string();
        assert!(!args.iter().any(|arg| arg == "--to_step"));
        assert!(args
            .windows(2)
            .any(|args| { args[0] == "--output" && args[1] == final_xclbin }));
        assert_eq!(
            fs_err::read(dir.path().join("floorplan.xclbin")).expect("published xclbin"),
            b"final full xclbin"
        );
        let metrics: serde_json::Value = serde_json::from_slice(
            &fs_err::read(dir.path().join(IMPLEMENTATION_METRICS)).expect("read metrics"),
        )
        .expect("parse metrics");
        assert_eq!(metrics["candidate_index"], 1);
        assert_eq!(metrics["fmax_mhz"], final_fmax);
        assert_ne!(metrics["fmax_mhz"], 360.0);
        let diagnostics: serde_json::Value = serde_json::from_slice(
            &fs_err::read(dir.path().join(CANDIDATE_ROOT).join(CANDIDATE_DIAGNOSTICS))
                .expect("read exploration diagnostics"),
        )
        .expect("parse exploration diagnostics");
        assert_eq!(diagnostics[1]["fmax_mhz"], 360.0);
    }

    #[test]
    fn equal_fmax_prefers_lower_candidate_index() {
        let outcomes = vec![success(4, 350.0), success(1, 350.0), success(0, 349.0)];
        let winner = winner_index(&outcomes).expect("winner");
        assert_eq!(outcomes[winner].candidate().index, 1);
    }

    #[test]
    fn all_fail_never_invokes_publication() {
        let dir = tempfile::tempdir().expect("tempdir");
        let active = dir.path().join(FLOORPLAN_XDC);
        let state_path = dir.path().join("tapa.json");
        let rtl_path = dir.path().join("rtl").join("Top.v");
        fs_err::create_dir_all(rtl_path.parent().expect("RTL parent")).expect("RTL directory");
        fs_err::write(&active, "previous floorplan").expect("write active marker");
        fs_err::write(&state_path, "previous state").expect("write state");
        fs_err::write(&rtl_path, "previous RTL").expect("write RTL");
        let CandidateOutcome::Success(mut slow) = success(0, 320.0) else {
            unreachable!()
        };
        slow.output.timing.as_mut().expect("timing").wns_ns = -0.125;
        let outcomes = vec![ImplementationWinner::from_link(
            slow.candidate,
            slow.output,
            Target::XilinxVitis,
            None,
        )];
        let published = std::cell::Cell::new(false);

        let error = finish_with_winner(outcomes, &[], &SlashZipPackRunner, |_| {
            published.set(true);
            fs_err::write(&active, "new floorplan")?;
            fs_err::write(&state_path, "new state")?;
            fs_err::write(&rtl_path, "new RTL")?;
            Ok(())
        })
        .expect_err("all failures must reject publication");

        assert!(!published.get());
        assert!(error.to_string().contains("candidate_000"));
        assert!(error.to_string().contains("WNS -0.125 ns, Fmax 320 MHz"));
        assert!(error.to_string().contains("exact logic cap 0.900000000"));
        assert!(error
            .to_string()
            .contains("effective block cap 1.000000000"));
        assert_eq!(
            fs_err::read_to_string(active).expect("read active marker"),
            "previous floorplan"
        );
        assert_eq!(
            fs_err::read_to_string(state_path).expect("read state"),
            "previous state"
        );
        assert_eq!(
            fs_err::read_to_string(rtl_path).expect("read RTL"),
            "previous RTL"
        );
    }

    #[test]
    fn candidates_use_disjoint_generated_and_tool_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = CandidatePaths::new(dir.path(), 0, "Top");
        let second = CandidatePaths::new(dir.path(), 1, "Top");

        for (left, right) in [
            (&first.rtl, &second.rtl),
            (&first.xo, &second.xo),
            (&first.zip, &second.zip),
            (&first.temp, &second.temp),
            (&first.artifacts, &second.artifacts),
        ] {
            assert_ne!(left, right);
            assert!(left.starts_with(&first.root));
            assert!(right.starts_with(&second.root));
        }
        assert!(!first.temp.starts_with(&first.artifacts));
        assert!(!second.temp.starts_with(&second.artifacts));
    }

    #[test]
    fn slash_candidate_is_packaged_as_a_k5_zip_not_an_xo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = CandidatePaths::new(dir.path(), 0, "Top");
        paths.recreate().expect("candidate directories");
        fs_err::write(
            paths.rtl.join("Top.v"),
            "module Top(input wire ap_clk, input wire [31:0] n); endmodule\n",
        )
        .expect("write RTL");
        fs_err::write(dir.path().join("report.yaml"), "candidate: report\n").expect("write report");
        let mut state = crate::testutil::state_from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "Top", "target": "xilinx-slash",
                "tasks": {"Top": {"readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "lower",
                    "synth": "hls", "ports": [{"cat": "scalar", "name": "n", "type": "int", "width": 32}],
                    "tasks": {}, "fifos": {}}}
            }"#,
        );
        state.flow.part_num = Some("xcv80-lsva4737-2MHP-e-S".into());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));

        let package = package_candidate(
            &SlashZipPackRunner,
            &state,
            &paths,
            dir.path(),
            Target::XilinxSlash,
        )
        .expect("package SLASH candidate");

        assert_eq!(package, crate::util::utf8(&paths.zip));
        assert!(paths.zip.is_file());
        assert!(!paths.xo.exists());
        let mut archive = zip::ZipArchive::new(fs_err::File::open(&paths.zip).expect("open ZIP"))
            .expect("parse ZIP");
        drop(
            archive
                .by_name("impl/ip/component.xml")
                .expect("impl/ip/component.xml"),
        );
        drop(archive.by_name("hls_data.json").expect("hls_data.json"));
        drop(archive.by_name("tapa.json").expect("tapa.json"));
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
        let outcome = success(0, 350.0);
        let feasible = serde_json::to_value(CandidateDiagnostic::from_outcome(&outcome))
            .expect("serialize feasible diagnostic");
        assert_eq!(feasible["requested_utilization_cap"], 0.9);
        assert_eq!(feasible["effective_block_utilization_cap"], 1.0);
        assert_eq!(feasible["multilevel_block_margin_applied"], true);
        assert!(feasible.get("xclbin").is_none());

        let infeasible = InfeasibleCandidate {
            index: 1,
            caps: exact_caps(0.8, 0.9),
        };
        let infeasible = serde_json::to_value(CandidateDiagnostic::from_infeasible(&infeasible))
            .expect("serialize infeasible diagnostic");
        assert_eq!(infeasible["requested_utilization_cap"], 0.8);
        assert_eq!(infeasible["effective_block_utilization_cap"], 0.9);
        assert_eq!(infeasible["multilevel_block_margin_applied"], true);
        assert!(infeasible.get("xclbin").is_none());
    }

    #[test]
    fn relaxing_candidate_metrics_name_requested_and_realized_utilization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_timing = dir.path().join("candidate.rpt");
        fs_err::write(&source_timing, "timing").expect("write timing");
        let source_bitstream = dir.path().join("candidate.vbin");
        fs_err::write(&source_bitstream, "vbin").expect("write bitstream");
        let CandidateOutcome::Success(mut winner) = success(0, 350.0) else {
            unreachable!("success helper returns a winner")
        };
        winner.candidate.caps = CandidateCaps::relaxing(0.7);
        winner.candidate.realized_max_utilization = 0.82;
        winner.output.timing_report = Some(crate::util::utf8(source_timing));
        winner.output.bitstream = crate::util::utf8(source_bitstream);

        winner
            .publish_artifacts(dir.path(), 300)
            .expect("publish metrics");
        let metrics: serde_json::Value = serde_json::from_slice(
            &fs_err::read(dir.path().join(IMPLEMENTATION_METRICS)).expect("read metrics"),
        )
        .expect("parse metrics");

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
            tapa_ir::Area {
                lut: 110_400,
                ff: 110_400,
                bram_18k: 0,
                dsp: 0,
                uram: 0,
            },
        );

        let realized = realized_max_utilization(&floorplan).expect("valid utilization");

        assert!((realized - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn implementation_target_dispatches_by_flow_and_validates_platform_and_clock() {
        let graph = tapa_ir::TaskGraph::from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "Top", "target": "xilinx-vitis",
                "tasks": {"Top": {"readable_name":"Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level":"lower",
                    "synth":"hls", "ports":[], "self_area":{"lut":1}}}
            }"#,
        )
        .expect("graph");
        let mut state = WorkState::new(graph);
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".to_string());
        state.flow.platform = Some("xilinx_u280_test".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        let args = super::super::tests::test_args();
        let target = validate_target(&state, &args).expect("valid target");
        assert_eq!(target.platform, "xilinx_u280_test");
        assert_eq!(target.vpp, "v++");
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
        assert_eq!(target.flow, Target::XilinxVitis);
        assert_eq!(target.platform, "slash_v80_service");
        assert_eq!(target.target_mhz, 300);

        state.flow.part_num = Some("xcvc1902-vsva2197-2MP-e-S".to_string());
        state.flow.platform = Some("xilinx_vck190_base_202410_1".to_string());
        let target = validate_target(&state, &args).expect("Vitis implementation accepts Versal");
        assert_eq!(target.flow, Target::XilinxVitis);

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
        assert_eq!(target.flow, Target::XilinxSlash);
        assert_eq!(
            (&*target.slashkit, &*target.vivado),
            ("slash-custom", "vivado-custom")
        );
        assert_eq!(target.platform, "slash_v80_service");
        assert_eq!(target.target_mhz, 300);
        state.flow.platform = Some("slash_v80_compute".into());
        let target = validate_target(&state, &args).expect("compute DSE target");
        assert_eq!(target.platform, "slash_v80_compute");
        assert_eq!(target.target_mhz, 300);
    }
}
