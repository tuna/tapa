//! Pure-Rust linking of one K5 package through SLASH.

mod hooks;
mod package;
mod vbin;

use camino::{Utf8Path, Utf8PathBuf};
use serde::ser::{SerializeMap as _, Serializer as _};

use super::{remove_stale_output, stage_file, validate_input, LinkFiles, LinkOutput, RoutedTiming};
use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};
use crate::tools::vitis::timing::{KernelTiming, TimingSummary};
use crate::ToolValue;

const KERNEL_CLOCK: &str = "user_clk";
const FIXED_CLOCK: &str = "clk_wizard_0_clk_out1_1";
const HLS_DATA_NAME: &str = "hls_data.json";
const CONFIG_NAME: &str = "config.cfg";
const METRICS_NAME: &str = "link-metrics.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashLinkMode {
    Hardware,
    Simulation,
}

impl SlashLinkMode {
    const fn slashkit_name(self) -> &'static str {
        match self {
            Self::Hardware => "hw",
            Self::Simulation => "sim",
        }
    }

    const fn system_map_platform(self) -> &'static str {
        match self {
            Self::Hardware => "Hardware",
            Self::Simulation => "Simulation",
        }
    }
}

#[derive(Debug)]
pub struct SlashLinkJob {
    pub platform: &'static crate::SlashPlatform,
    pub package: Utf8PathBuf,
    pub config: Utf8PathBuf,
    pub output: Utf8PathBuf,
    /// Per-link directory, conventionally `<work>/link`.
    pub work_dir: Utf8PathBuf,
    /// Program names are passed to ToolRunner verbatim and resolved on the
    /// tool host, never through the local process's PATH.
    pub slashkit: String,
    pub vivado: String,
    pub jobs: u32,
    pub target_mhz: u32,
    pub floorplan_xdc: Option<Utf8PathBuf>,
    pub mode: SlashLinkMode,
}

fn resolve_tool_host_program(runner: &dyn ToolRunner, program: &str) -> Result<String> {
    if Utf8Path::new(program).is_absolute() {
        return Ok(program.to_string());
    }
    let output = runner.run(&ToolInvocation::new("which").arg(program))?;
    if output.exit_code != 0 {
        return Err(slash_error(format!(
            "cannot resolve `{program}` on the tool host: {}",
            output.stderr.trim()
        )));
    }
    let resolved = output.stdout.trim();
    if !Utf8Path::new(resolved).is_absolute() {
        return Err(slash_error(format!(
            "tool-host resolution of `{program}` did not return an absolute path: `{resolved}`"
        )));
    }
    Ok(resolved.to_string())
}

/// Slashkit looks up hls_data.json two levels above ip/component.xml.
/// Keep that relationship and the hook paths intact when relocating a job.
fn staging_paths(
    work: &Utf8Path,
    files: &LinkFiles,
    relocate_metrics: bool,
) -> Result<(Utf8PathBuf, Utf8PathBuf)> {
    let solution = work
        .parent()
        .ok_or_else(|| slash_error(format!("SLASH link work directory `{work}` has no parent")))?;
    if relocate_metrics
        || files.occupied(solution, &[HLS_DATA_NAME])?
        || files.occupied(
            work,
            &[
                "ip",
                CONFIG_NAME,
                hooks::HOOK_NAME,
                hooks::PLACE_HOOK_NAME,
                hooks::FLOORPLAN_XDC_NAME,
                hooks::HBM_SLICES,
                hooks::CONTROL_COVERAGE,
            ],
        )?
    {
        let solution = crate::util::utf8(tempfile::tempdir_in(work)?.keep());
        let work = solution.join("link");
        fs_err::create_dir_all(&work)?;
        log::info!("SLASH link files in {work} to preserve existing inputs");
        return Ok((work, solution.join(HLS_DATA_NAME)));
    }
    Ok((work.to_owned(), solution.join(HLS_DATA_NAME)))
}

/// Link a K5 ZIP without Python, base-address relocation, or finalization.
/// Hardware requires a vbin and a fresh routed report. A missed kernel
/// period derates the recorded clock and fixed-shell violations only warn.
/// Simulation produces no timing report and keeps the requested clock.
pub fn link(runner: &dyn ToolRunner, job: &SlashLinkJob) -> Result<LinkOutput> {
    validate_job(job)?;
    let mut files = LinkFiles::new(XilinxError::SlashLink);
    let package = files.input(&job.package, "K5 package")?;
    let input_config = files.input(&job.config, "SLASH connectivity config")?;
    let floorplan_xdc = job
        .floorplan_xdc
        .as_deref()
        .map(|path| files.input(path, "floorplan XDC"))
        .transpose()?;
    let output = crate::util::absolutize(&job.output);
    if output.exists() {
        return Err(slash_error(format!(
            "SLASH output `{output}` already exists; use a fresh output path"
        )));
    }

    let root = crate::util::absolutize(&job.work_dir);
    fs_err::create_dir_all(&root)?;
    if let Some(parent) = output.parent() {
        fs_err::create_dir_all(parent)?;
    }
    files.output(&output)?;
    let timing_report = match job.mode {
        SlashLinkMode::Hardware => {
            let report = routed_timing_report(&output)?;
            // Only an existing report can overlap an input. Let slashkit
            // create the project directory on a fresh link.
            if report.exists() {
                files.output(&report)?;
            }
            Some(report)
        }
        SlashLinkMode::Simulation => None,
    };
    let relocate_metrics = files.occupied(&root, &[METRICS_NAME])?;
    let (work, hls_data) = staging_paths(&root, &files, relocate_metrics)?;
    let ip = work.join("ip");
    let metadata = package::extract_package(&package, &ip, &hls_data)?;

    let input_config_text = fs_err::read_to_string(&input_config)?;
    let (bindings, mut config_text) = crate::connectivity::prepare_slash_config(
        &input_config_text,
        &metadata.top_name,
        &metadata.ports,
        requested_hz(job.target_mhz),
        job.platform,
    )
    .map_err(XilinxError::SlashLink)?;
    if !config_text.ends_with('\n') {
        config_text.push('\n');
    }
    let region = format!("\n[user_region]\npre_synth={}\n", hooks::HOOK_NAME);
    if !config_text.ends_with(&region) {
        config_text.push_str(&region);
    }

    let config = stage_file(work.join(CONFIG_NAME), config_text.as_bytes())?;
    let [hook, place_hook] = hooks::stage(&work, &bindings, floorplan_xdc.is_some(), job.mode)?;
    let floorplan_xdc = floorplan_xdc
        .map(|path| {
            stage_file(
                work.join(hooks::FLOORPLAN_XDC_NAME),
                fs_err::File::open(path)?,
            )
        })
        .transpose()?;
    // Resolve Vivado on the tool host only after all local staging succeeds.
    let component = ip.join("component.xml");
    let mut invocation = ToolInvocation {
        cwd: Some(work.clone()),
        uploads: vec![ip, hls_data],
        ..ToolInvocation::new(job.slashkit.clone())
    }
    .arg("link")
    .arg("-p")
    .arg(job.mode.slashkit_name())
    .arg("--vivado")
    .arg(resolve_tool_host_program(runner, &job.vivado)?)
    .arg("--jobs")
    .arg(job.jobs.to_string())
    .arg("-c")
    .input_arg(ToolValue::path(config))
    .arg("-k")
    .arg(ToolValue::path(component))
    .arg("-o")
    .output_arg(ToolValue::path(&output))
    .arg("--clock-hz")
    .arg(requested_hz(job.target_mhz).to_string())
    .arg("--pre-synth-tcls")
    .input_arg(ToolValue::path(hook));
    invocation.uploads.push(place_hook);
    invocation.uploads.extend(floorplan_xdc);
    if let Some(report) = &timing_report {
        remove_stale_output(report)?;
        invocation.downloads.push(report.clone());
    }
    let tool_output = super::run_checked(runner, &invocation)?;
    let metrics_dir = if relocate_metrics { &work } else { &root };
    finish_link(job, output, metrics_dir, timing_report, tool_output)
}

fn validate_vbin(job: &SlashLinkJob, output: &Utf8Path) -> Result<u64> {
    validate_input(output, "SLASH vbin output", XilinxError::SlashLink)?;

    let system_map = vbin::read_system_map(output)?;
    if system_map.platform != job.mode.system_map_platform() {
        return Err(slash_error(format!(
            "SLASH {} vbin has Platform `{}`, expected `{}`",
            job.mode.slashkit_name(),
            system_map.platform,
            job.mode.system_map_platform(),
        )));
    }
    let shell = system_map.shell_type();
    if shell != job.platform.shell {
        return Err(slash_error(format!(
            "SLASH vbin has ShellType `{}`, expected `{}` for `{}`",
            shell, job.platform.shell, job.platform.name,
        )));
    }
    Ok(system_map.clock_hz)
}

fn finish_link(
    job: &SlashLinkJob,
    output: Utf8PathBuf,
    work: &Utf8Path,
    timing_report: Option<Utf8PathBuf>,
    tool_output: ToolOutput,
) -> Result<LinkOutput> {
    let vbin_hz = validate_vbin(job, &output)?;
    let requested_hz = requested_hz(job.target_mhz);
    let (timing, recorded_hz) = if let Some(timing_report) = timing_report {
        validate_input(
            &timing_report,
            "SLASH routed timing report",
            XilinxError::SlashLink,
        )?;
        let report = fs_err::read_to_string(&timing_report)?;
        let summary = TimingSummary::named(&report, KERNEL_CLOCK)?;
        let timing = summary.kernel;
        let fixed_wns_ns = summary.wns(FIXED_CLOCK)?;
        let kernel_whs_ns = summary.whs(KERNEL_CLOCK)?;
        let clock_hz = recorded_clock_hz(requested_hz, &timing)?;
        if clock_hz < requested_hz {
            log::warn!(
                "SLASH routed kernel timing did not meet {} MHz; recording {:.6} MHz in `{}`",
                job.target_mhz,
                hz_to_mhz(clock_hz),
                output,
            );
        }
        if kernel_whs_ns < 0.0 {
            log::warn!(
                "SLASH kernel clock `{KERNEL_CLOCK}` has hold WHS {kernel_whs_ns:.3} ns; \
                     the vbin is retained without clock derating",
            );
        }
        if fixed_wns_ns < 0.0 {
            log::warn!(
                "SLASH fixed domain `{FIXED_CLOCK}` has WNS {fixed_wns_ns:.3} ns; \
                     leaving shell timing unchanged",
            );
        }
        let routed = RoutedTiming {
            kernel: timing,
            report: timing_report,
        };
        (Some((routed, fixed_wns_ns)), clock_hz)
    } else {
        (None, requested_hz)
    };
    if vbin_hz != recorded_hz {
        vbin::rewrite_clock(&output, recorded_hz)?;
    }

    let kernel_mhz = hz_to_mhz(recorded_hz);
    stage_metrics(work, job, kernel_mhz, timing.as_ref())?;
    Ok(LinkOutput {
        bitstream: output,
        requested_mhz: job.target_mhz,
        recorded_mhz: kernel_mhz,
        timing: timing.map(|(routed, _)| routed),
        stdout: tool_output.stdout,
        stderr: tool_output.stderr,
    })
}

fn requested_hz(target_mhz: u32) -> u64 {
    u64::from(target_mhz) * 1_000_000
}

fn validate_job(job: &SlashLinkJob) -> Result<()> {
    if job.output.extension() != Some("vbin") {
        return Err(slash_error(
            "SLASH link output must use the .vbin extension",
        ));
    }
    if job.target_mhz == 0 {
        return Err(XilinxError::InvalidFrequency(
            "SLASH target frequency must be positive, got `0` MHz".into(),
        ));
    }
    if job.jobs == 0 {
        return Err(slash_error("SLASH job count must be positive"));
    }
    if job.slashkit.trim().is_empty() || job.vivado.trim().is_empty() {
        return Err(slash_error("SLASH tool names must not be empty"));
    }
    Ok(())
}

fn routed_timing_report(output: &Utf8Path) -> Result<Utf8PathBuf> {
    let stem = output
        .file_stem()
        .ok_or_else(|| slash_error(format!("SLASH output `{output}` has no file stem")))?;
    let mut project = stem
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if project.is_empty() {
        project.push_str("proj");
    }
    if project.starts_with(|character: char| character.is_ascii_digit()) {
        project.insert(0, '_');
    }
    Ok(Utf8PathBuf::from(format!("{output}.prj"))
        .join("slash_rm")
        .join(format!("report_timing_{project}.txt")))
}

fn recorded_clock_hz(requested_hz: u64, timing: &KernelTiming) -> Result<u64> {
    // TimingSummary checked the period. Conversion floors positive Hz,
    // saturating above u64::MAX where the smaller request always wins.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "SLASH records whole Hz up to the requested clock"
    )]
    let hz = (1_000_000_000.0 / timing.achieved_period_ns) as u64;
    let recorded = hz.min(requested_hz);
    if recorded == 0 {
        return Err(slash_error(format!(
            "SLASH achieved clock is invalid for period {} ns and WNS {} ns",
            timing.achieved_period_ns, timing.wns_ns,
        )));
    }
    Ok(recorded)
}

fn hz_to_mhz(hz: u64) -> f64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "recorded SLASH clocks are capped by a u32-MHz request"
    )]
    (hz as f64 / 1_000_000.0)
}

/// Both modes record the requested and actual clocks. Only hardware
/// provides the routed kernel and fixed domain measurements.
fn stage_metrics(
    work: &Utf8Path,
    job: &SlashLinkJob,
    recorded_mhz: f64,
    timing: Option<&(RoutedTiming, f64)>,
) -> Result<()> {
    let mut bytes = Vec::new();
    let mut writer = serde_json::Serializer::pretty(&mut bytes);
    let mut metrics = writer.serialize_map(None)?;
    metrics.serialize_entry("platform", job.platform.name)?;
    metrics.serialize_entry("shell_type", job.platform.shell)?;
    metrics.serialize_entry("requested_mhz", &job.target_mhz)?;
    metrics.serialize_entry("recorded_mhz", &recorded_mhz)?;
    if let Some((routed, fixed_wns_ns)) = timing {
        metrics.serialize_entry("kernel_wns_ns", &routed.kernel.wns_ns)?;
        metrics.serialize_entry("kernel_fmax_mhz", &routed.kernel.fmax_mhz)?;
        metrics.serialize_entry("timing_closed", &(routed.kernel.wns_ns >= 0.0))?;
        metrics.serialize_entry("fixed_domain_wns_ns", fixed_wns_ns)?;
        metrics.serialize_entry("timing_report", &routed.report)?;
    }
    metrics.end()?;
    bytes.push(b'\n');
    stage_file(work.join(METRICS_NAME), bytes.as_slice())?;
    Ok(())
}

fn slash_error(detail: impl Into<String>) -> XilinxError {
    XilinxError::SlashLink(detail.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockToolRunner;

    fn fixture(name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from(format!(
            "{}/testdata/slash/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
    }

    fn assert_registered_placement_hooks(work: &Utf8Path) {
        let hook = fs_err::read_to_string(work.join("tapa_pre_synth.tcl")).expect("hook");
        assert!(hook.contains("strategy Congestion_SSI_SpreadLogic_high"));
        assert!(hook.contains("add_files -fileset utils_1"));
        assert!(hook.contains("STEPS.PLACE_DESIGN.TCL.PRE"));
        assert!(hook.contains("[get_files [file tail $tapa_place_hook]]"));
        assert!(!hook.contains("STEPS.OPT_DESIGN.TCL.PRE"));
        assert!(!hook.contains("add_files -fileset constrs_1"));
        assert!(!hook.contains("create_clock"));
        assert!(!hook.contains("assign_bd_address"));
        assert!(!hook.contains("020200010000"));

        assert!(hook.contains("set selected [list 0 1 2]"));
        assert!(hook.contains("hbm-slices.tsv"));
        assert!(hook.contains("axi_register_slice:2.1"));

        let placement =
            fs_err::read_to_string(work.join("tapa_pre_place.tcl")).expect("placement hook");
        assert!(placement.contains("source [file join $tapa_place_hook_dir floorplan.xdc]"));
        assert!(placement.contains("USER_SLR_ASSIGNMENT SLR2"));
        assert!(placement.contains("tapa_rm_uram_used > $tapa_rm_uram_capacity"));
        assert!(placement.contains("REF_NAME =~ \"URAM288*\" && IS_PRIMITIVE == 1"));
        assert!(placement.contains(
            "filter [get_nets -quiet -hierarchical -top_net_of_hierarchical_group] {TYPE == SIGNAL && FLAT_PIN_COUNT > 128}"
        ));
        assert!(placement.contains(hooks::CONTROL_COVERAGE));
        assert!(placement.contains("FORCE_MAX_FANOUT 64"));
        assert!(placement.ends_with(include_str!("control_replication.tcl")));
    }

    fn service() -> &'static crate::SlashPlatform {
        crate::find_slash_platform("slash_v80_service").expect("service")
    }

    fn job(root: &Utf8Path, mode: SlashLinkMode) -> SlashLinkJob {
        SlashLinkJob {
            platform: service(),
            package: fixture("vadd-package.zip"),
            config: fixture("vadd-config.cfg"),
            output: root.join(format!("vadd.{}.vbin", mode.slashkit_name())),
            work_dir: root.join("work").join("link"),
            slashkit: "/tool-host/bin/slashkit".into(),
            vivado: "/tool-host/bin/vivado".into(),
            jobs: 1,
            target_mhz: 300,
            floorplan_xdc: None,
            mode,
        }
    }

    fn job_at_400_mhz(root: &Utf8Path, mode: SlashLinkMode) -> (SlashLinkJob, String) {
        let mut job = job(root, mode);
        let text = fs_err::read_to_string(&job.config)
            .expect("config")
            .replace("300000000", "400000000");
        job.config = root.join("vadd.cfg");
        job.target_mhz = 400;
        fs_err::write(&job.config, &text).expect("400 MHz config");
        (job, text)
    }

    fn invocation(job: &SlashLinkJob) -> ToolInvocation {
        let runner = MockToolRunner::new();
        runner.push_ok(
            "which",
            ToolOutput {
                stdout: "/tool-host/bin/vivado".into(),
                ..ToolOutput::default()
            },
        );
        runner.push_failure(&job.slashkit, 1, "stop after invocation");
        link(&runner, job).unwrap_err();
        let [which, call] = runner.calls().try_into().expect("which then slashkit");
        assert_eq!(which.program, "which");
        assert_eq!(which.local_args(), [job.vivado.as_str()]);
        call
    }

    fn read_metrics(work: &Utf8Path) -> serde_json::Value {
        serde_json::from_slice(&fs_err::read(work.join(METRICS_NAME)).expect("read metrics"))
            .expect("metrics JSON")
    }

    #[test]
    fn parses_real_kernel_and_fixed_rows_without_global_timing_failure() {
        // These historical reports use tapa_user_clk; production uses user_clk.
        let vadd = fs_err::read_to_string(fixture("vadd-routed-timing.rpt")).expect("vadd report");
        let summary = TimingSummary::named(&vadd, "tapa_user_clk").expect("kernel row");
        let timing = summary.kernel;
        let fixed_wns_ns = summary.wns(FIXED_CLOCK).expect("fixed row");
        assert_eq!(timing.reported_target_period_ns, 3.333);
        assert_eq!(timing.wns_ns, 0.006);
        assert!(timing.fmax_mhz > 300.0);
        assert_eq!(fixed_wns_ns, -0.592);
        assert!(vadd.contains("Timing constraints are not met"));

        let callipepla = fs_err::read_to_string(fixture("callipepla-routed-timing.rpt"))
            .expect("Callipepla report");
        let summary = TimingSummary::named(&callipepla, "tapa_user_clk")
            .expect("negative kernel slack is data");
        let timing = summary.kernel;
        let fixed_wns_ns = summary
            .wns(FIXED_CLOCK)
            .expect("negative fixed slack is data");
        assert_eq!(timing.wns_ns, -5.529);
        assert_eq!(fixed_wns_ns, -1.023);
    }

    #[test]
    fn extraction_and_generated_hooks_preserve_existing_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let mut job = job(&crate::util::utf8(temp.path()), SlashLinkMode::Hardware);
        job.vivado = "vivado".into();
        let work = &job.work_dir;
        let source = work.join("ip/user.cfg");
        fs_err::create_dir_all(work.join("ip")).unwrap();
        let config = fs_err::read(&job.config).unwrap();
        fs_err::write(&source, &config).unwrap();
        job.config = source;
        let xdc = work.join(hooks::HOOK_NAME);
        fs_err::write(&xdc, "# constraints").unwrap();
        job.floorplan_xdc = Some(xdc.clone());

        let staged = invocation(&job).cwd.unwrap();
        assert_eq!(fs_err::read(job.config).unwrap(), config);
        assert_eq!(fs_err::read_to_string(xdc).unwrap(), "# constraints");
        assert_eq!(
            fs_err::read_to_string(staged.join("floorplan.xdc")).unwrap(),
            "# constraints"
        );
        assert!(staged.join("ip/component.xml").is_file());
        assert!(staged.with_file_name("hls_data.json").is_file());
        assert_registered_placement_hooks(&staged);
    }

    #[test]
    fn hardware_invocation_transfers_only_required_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = crate::util::utf8(temp.path());
        let floorplan = root.join("floorplan-input.xdc");
        fs_err::write(&floorplan, "# floorplan\n").expect("write floorplan");
        let (mut job, config_text) = job_at_400_mhz(&root, SlashLinkMode::Hardware);
        job.vivado = "vivado-on-tool-host".into();
        job.jobs = 3;
        job.floorplan_xdc = Some(floorplan);
        let work = &job.work_dir;
        let report_path = routed_timing_report(&job.output).expect("report path");
        fs_err::create_dir_all(work).unwrap();
        for name in [hooks::HOOK_NAME, hooks::HBM_SLICES, hooks::CONTROL_COVERAGE] {
            fs_err::hard_link(&job.config, work.join(name)).unwrap();
        }
        let call = invocation(&job);
        assert_eq!(fs_err::read_to_string(&job.config).unwrap(), config_text);
        assert!(!work.join(hooks::HBM_SLICES).exists());
        assert!(!work.join(hooks::CONTROL_COVERAGE).exists());
        assert_eq!(call.program, "/tool-host/bin/slashkit");
        let args = call.local_args();
        assert!(args.windows(2).any(|pair| pair == ["-p", "hw"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--pre-synth-tcls", work.join("tapa_pre_synth.tcl").as_str()]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--vivado", "/tool-host/bin/vivado"]));
        assert_eq!(call.downloads, vec![job.output.clone(), report_path]);
        assert_eq!(call.uploads.len(), 6);
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--clock-hz", "400000000"]));
        assert!(call.uploads.contains(&work.join("floorplan.xdc")));
        assert!(call.uploads.contains(&work.join("tapa_pre_place.tcl")));
        assert!(call.uploads.contains(&work.join("ip")));
        assert!(call
            .uploads
            .contains(&root.join("work").join("hls_data.json")));
        assert!(!args.iter().any(|arg| arg.contains("python")));

        let config = fs_err::read_to_string(work.join("config.cfg")).expect("staged config");
        assert!(config.contains("[user_region]\npre_synth=tapa_pre_synth.tcl"));
        assert!(config.contains("freqhz=400000000"));
        assert!(work.join("ip").join("component.xml").is_file());
        assert_registered_placement_hooks(work);

        job.floorplan_xdc = Some(work.join("floorplan.xdc"));
        job.config = work.join("config.cfg");
        let rerun = invocation(&job);
        let args = rerun.local_args();
        let staged = &args
            .windows(2)
            .find(|pair| pair[0] == "-c")
            .expect("staged config")[1];
        assert_ne!(staged, job.config.as_str());
        assert_eq!(fs_err::read_to_string(&job.config).unwrap(), config);
        assert_eq!(fs_err::read_to_string(staged).unwrap(), config);
        assert_eq!(
            fs_err::read(work.join("floorplan.xdc")).expect("staged floorplan"),
            b"# floorplan\n"
        );
    }

    fn late_report() -> String {
        // The historical fixture predates SLASH's `user_clk` rename.
        fs_err::read_to_string(fixture("callipepla-routed-timing.rpt"))
            .expect("timing fixture")
            .replace("tapa_user_clk", KERNEL_CLOCK)
    }

    #[test]
    fn hardware_link_requires_its_own_routed_report() {
        let temp = tempfile::tempdir().unwrap();
        let mut job = job(&crate::util::utf8(temp.path()), SlashLinkMode::Hardware);
        let report = routed_timing_report(&job.output).unwrap();
        fs_err::create_dir_all(report.parent().unwrap()).unwrap();
        let runner = MockToolRunner::new();
        runner.push_ok(&job.slashkit, ToolOutput::default());
        let vbin = fs_err::read(fixture("vadd-gzip.vbin")).unwrap();
        runner.attach_download(&job.output, vbin.clone());

        job.floorplan_xdc = Some(report.clone());
        fs_err::write(&report, "# constraints").unwrap();
        let error = link(&runner, &job).expect_err("the report would replace the XDC");
        assert!(error.to_string().contains(report.as_str()), "{error}");
        assert!(runner.calls().is_empty());
        assert_eq!(fs_err::read_to_string(&report).unwrap(), "# constraints");

        job.floorplan_xdc = None;
        fs_err::write(&report, late_report()).unwrap();
        let error = link(&runner, &job).expect_err("slashkit did not produce a new report");
        assert!(error.to_string().contains(report.as_str()), "{error}");
        assert_eq!(fs_err::read(job.output).unwrap(), vbin);
        assert!(!job.work_dir.join(METRICS_NAME).exists());
    }

    #[test]
    fn hardware_finish_link_derates_the_recorded_clock_and_rewrites_the_vbin() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = crate::util::utf8(temp.path());
        let job = SlashLinkJob {
            output: root.join("callipepla.hw.vbin"),
            ..job(&root, SlashLinkMode::Hardware)
        };
        let report_path = routed_timing_report(&job.output).expect("report path");
        let runner = MockToolRunner::new();
        runner.push_ok(
            &job.slashkit,
            ToolOutput {
                exit_code: 0,
                stdout: "linked".into(),
                stderr: "warning".into(),
            },
        );
        runner.attach_download(
            &job.output,
            fs_err::read(fixture("vadd-gzip.vbin")).unwrap(),
        );
        runner.attach_download(&report_path, late_report());
        let result = link(&runner, &job).expect("negative kernel/fixed slack still links");

        let timing = result.timing.expect("hardware timing");
        let expected_recorded =
            recorded_clock_hz(300_000_000, &timing.kernel).expect("recorded clock");
        assert!(expected_recorded < 300_000_000);
        assert_eq!(result.recorded_mhz, hz_to_mhz(expected_recorded));
        assert_eq!(result.bitstream, job.output);
        assert_eq!(timing.report, report_path);
        assert_eq!(result.stdout, "linked");
        assert_eq!(result.stderr, "warning");
        assert_eq!(
            vbin::read_system_map(&result.bitstream)
                .expect("rewritten map")
                .clock_hz,
            expected_recorded,
        );

        let metrics = read_metrics(&job.work_dir);
        assert_eq!(metrics["platform"], "slash_v80_service");
        assert_eq!(metrics["shell_type"], "service");
        assert_eq!(metrics["requested_mhz"], 300);
        assert_eq!(metrics["recorded_mhz"], result.recorded_mhz);
        assert_eq!(metrics["kernel_wns_ns"], -5.529);
        assert_eq!(metrics["fixed_domain_wns_ns"], -1.023);
        assert_eq!(metrics["timing_closed"], false);
        assert_eq!(metrics["timing_report"], report_path.as_str());
    }

    #[test]
    fn simulation_mode_is_forwarded_to_the_tool_host() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = crate::util::utf8(temp.path());
        let job = SlashLinkJob {
            slashkit: "slashkit-not-on-local-path".into(),
            vivado: "vivado-not-on-local-path".into(),
            ..job(&root, SlashLinkMode::Simulation)
        };
        let invocation = invocation(&job);
        assert_eq!(invocation.program, "slashkit-not-on-local-path");
        assert!(invocation
            .local_args()
            .windows(2)
            .any(|pair| pair == ["-p", "sim"]));
        assert!(invocation
            .local_args()
            .windows(2)
            .any(|pair| pair == ["--vivado", "/tool-host/bin/vivado"]));
        assert_eq!(invocation.downloads, vec![job.output]);
    }

    #[test]
    fn simulation_finish_link_needs_no_timing_report() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = crate::util::utf8(temp.path());
        // Slashkit's fixture carries 300 MHz. The output and metrics
        // must agree on the requested clock even without a report.
        let (job, _) = job_at_400_mhz(&root, SlashLinkMode::Simulation);
        let runner = MockToolRunner::new();
        runner.push_ok(
            &job.slashkit,
            ToolOutput {
                stdout: "simulated".into(),
                ..ToolOutput::default()
            },
        );
        runner.attach_output(fs_err::read(fixture("vadd-sim.vbin")).unwrap());
        let result = link(&runner, &job).expect("simulation link needs no routed timing report");

        assert_eq!(result.bitstream, job.output);
        assert_eq!(result.requested_mhz, 400);
        assert_eq!(result.recorded_mhz, 400.0);
        assert_eq!(result.timing, None);
        assert_eq!(result.stdout, "simulated");
        assert_eq!(
            vbin::read_system_map(&result.bitstream)
                .expect("simulation map")
                .clock_hz,
            400_000_000,
            "the simulation vbin is recorded at the requested clock, not derated",
        );

        let metrics = read_metrics(&job.work_dir);
        assert_eq!(metrics["platform"], "slash_v80_service");
        assert_eq!(metrics["requested_mhz"], 400);
        assert_eq!(metrics["recorded_mhz"], 400.0);
        for field in [
            "kernel_wns_ns",
            "kernel_fmax_mhz",
            "timing_closed",
            "fixed_domain_wns_ns",
            "timing_report",
        ] {
            assert!(
                metrics.get(field).is_none(),
                "simulation metrics must omit `{field}`",
            );
        }
    }

    #[test]
    fn report_path_matches_pinned_slashkit_project_sanitization() {
        assert_eq!(
            routed_timing_report(Utf8Path::new("/tmp/9-vadd.hw.vbin"))
                .expect("report path")
                .as_str(),
            "/tmp/9-vadd.hw.vbin.prj/slash_rm/report_timing__9_vadd_hw.txt",
        );
    }
}
