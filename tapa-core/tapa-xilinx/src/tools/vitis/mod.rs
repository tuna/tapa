//! Direct `v++ --link` orchestration and implementation timing extraction.

use crate::ToolValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use camino::{Utf8Path, Utf8PathBuf};
use tapa_ir::ClockPeriod;
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};

pub mod timing;

use self::timing::{parse_kernel_timing_summary, TimingSummary};
use super::{
    aie::link as aie_link, remove_stale_output, requested_hz, stage_file, validate_input,
    LinkFiles, LinkOutput, RoutedTiming,
};

const TIMING_REPORT_NAME: &str = "timing_summary.rpt";
const KERNEL_CLOCK_NAME: &str = "kernel_clock.txt";
/// The connectivity config respelled for `v++`, in the link work directory.
const LINK_CONFIG_NAME: &str = "connectivity.ini";
const FINAL_TIMING_HOOK_NAME: &str = "final_timing.tcl";
pub(super) const DEFAULT_VIVADO_THREADS: u32 = 2;

// The Versal SystemC bridge uses C declarations with unspecified parameter
// lists. XSIM's Clang accepts them. Host GCC 15 defaults to C23, where an
// empty parameter list means zero arguments.
const XSIM_CLANG: &str =
    "--vivado.prop=fileset.sim_1.xsim.elaborate.xelab.more_options={--cc clang}";

/// Vivado's advanced flow on Versal rejects EarlyBlockPlacement.
fn impl_step_props(versal: bool) -> [(&'static str, &'static str); 6] {
    let placement = if versal {
        "Explore"
    } else {
        "EarlyBlockPlacement"
    };
    [
        ("PHYS_OPT_DESIGN.IS_ENABLED", "1"),
        ("POST_ROUTE_PHYS_OPT_DESIGN.IS_ENABLED", "1"),
        ("OPT_DESIGN.ARGS.DIRECTIVE", "Explore"),
        ("PLACE_DESIGN.ARGS.DIRECTIVE", placement),
        ("PHYS_OPT_DESIGN.ARGS.DIRECTIVE", "Explore"),
        ("ROUTE_DESIGN.ARGS.DIRECTIVE", "Explore"),
    ]
}

/// Convert a requested clock period to the conservative whole-MHz value that
/// `v++ --kernel_frequency` accepts.
pub fn target_frequency_mhz(period: ClockPeriod) -> Result<u32> {
    1_000_000_u64
        .checked_div(period.picoseconds())
        .and_then(|mhz| u32::try_from(mhz).ok())
        .filter(|&mhz| mhz > 0)
        .ok_or_else(|| {
            XilinxError::InvalidFrequency(format!(
                "clock period `{period}` ns must produce a positive whole-MHz target"
            ))
        })
}

/// How much of the Vitis implementation flow to run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VitisLinkMode {
    /// Produce a hardware bitstream for a PL-only design.
    #[default]
    Full,
    /// Link the kernel and AI Engine graph. A custom controller can be
    /// requested even on platforms where it is not mandatory.
    WithAie { pl_control: bool },
    /// Stop after post-route physical optimization and read kernel timing.
    PostRouteTiming,
    /// Link the PL kernel and the AI Engine graph for embedded hardware emulation.
    HardwareEmulation,
}

#[derive(Debug)]
struct AieInputs {
    libadf: Utf8PathBuf,
    config: Utf8PathBuf,
    pl_control: Option<Utf8PathBuf>,
}

/// One portable Vitis link job.
///
/// `platform` must be an installed platform name. Platform paths are rejected
/// because they cannot be transferred safely to a remote tool host without
/// also resolving the files referenced by the platform.
#[derive(Debug, Clone, TypedBuilder)]
pub struct VitisLinkJob {
    pub kernel_name: String,
    pub xo: Utf8PathBuf,
    pub platform: String,
    /// Whole MHz requested for the kernel; AIE links convert it to Hz. Zero is rejected.
    pub target_mhz: u32,
    /// Per-job directory used as the tool working directory.
    pub work_dir: Utf8PathBuf,
    pub output_xclbin: Utf8PathBuf,
    /// The platform is a Versal device (`platform_is_versal`): `v++ --link`
    /// makes an `.xsa`, which `v++ --package` turns into `output_xclbin`, as
    /// for a design with an AI Engine graph on any platform.
    #[builder(default)]
    pub versal: bool,
    #[builder(default)]
    pub floorplan_xdc: Option<Utf8PathBuf>,
    #[builder(default)]
    pub connectivity_config: Option<Utf8PathBuf>,
    /// Direct source names escaped to avoid collisions with numbered memory
    /// lanes. Keep these from the top signature used to package the kernel.
    #[builder(default)]
    pub memory_aliases: BTreeMap<String, String>,
    /// Parallel Vivado synthesis job count for this link, forwarded to
    /// `--vivado.synth.jobs`. Acts as the per-link thread budget.
    #[builder(default = DEFAULT_VIVADO_THREADS)]
    pub vivado_threads: u32,
    #[builder(default)]
    pub mode: VitisLinkMode,
    /// Vitis linker/packager program, resolved by the ToolRunner on the tool host.
    #[builder(default = "v++".to_string())]
    pub vpp: String,
}

impl VitisLinkJob {
    /// Compact directory downloaded by remote runs.
    pub fn artifacts_dir(&self) -> Utf8PathBuf {
        self.work_dir.join("artifacts")
    }

    pub fn report_dir(&self) -> Utf8PathBuf {
        self.artifacts_dir().join("reports")
    }

    pub fn log_dir(&self) -> Utf8PathBuf {
        self.artifacts_dir().join("logs")
    }

    /// The implementation project stays outside the downloaded artifacts.
    pub fn temp_dir(&self) -> Utf8PathBuf {
        self.work_dir.join("vitis.tmp")
    }

    fn package_project(&self) -> Utf8PathBuf {
        self.work_dir.join("vitis.tmp.package")
    }
}

fn prepare_job(job: &VitisLinkJob) -> Result<VitisLinkJob> {
    if job.kernel_name.trim().is_empty() {
        return link_error("kernel name must not be empty");
    }
    if job.platform.trim().is_empty() {
        return link_error("platform must not be empty");
    }
    if !is_platform_name(&job.platform) {
        return link_error(format!(
            "platform `{}` must be an installed platform name, not a path",
            job.platform
        ));
    }
    if job.target_mhz == 0 {
        return Err(XilinxError::InvalidFrequency(
            "target frequency must be positive, got `0` MHz".into(),
        ));
    }
    validate_vpp(&job.vpp, job.vivado_threads)?;
    let mut resolved = job.clone();
    resolved.xo = super::artifact_path(&job.xo)?;
    resolved.output_xclbin = super::artifact_path(&job.output_xclbin)?;
    resolved.work_dir = super::link_path(&job.work_dir)?;
    let output = &resolved.output_xclbin;
    if job.mode == VitisLinkMode::PostRouteTiming {
        // A relative work symlink can resolve before a new output exists.
        let inside = |j: &VitisLinkJob| j.output_xclbin.starts_with(j.artifacts_dir());
        if !inside(&resolved) && !inside(job) {
            return link_error(format!(
                "post-route timing output `{output}` must be below artifacts directory `{}`",
                resolved.artifacts_dir()
            ));
        }
    }
    if output.extension() != Some("xclbin") {
        return link_error(format!(
            "Vitis link output `{output}` must use the `.xclbin` extension"
        ));
    }
    Ok(resolved)
}

pub(super) fn validate_vpp(vpp: &str, vivado_threads: u32) -> Result<()> {
    if vivado_threads == 0 {
        return link_error("Vivado thread count must be greater than zero, got `0`");
    }
    if vpp.trim().is_empty() {
        return link_error("v++ program name must not be empty");
    }
    Ok(())
}

/// Versal and AI Engine designs link to an XSA before packaging.
struct XsaLink {
    path: Utf8PathBuf,
    aie: Option<AieInputs>,
}

fn xsa_link(job: &VitisLinkJob, files: &mut LinkFiles) -> Result<Option<XsaLink>> {
    let aie = aie_inputs(job, files)?;
    let output = &job.output_xclbin;
    let path = if job.mode == VitisLinkMode::HardwareEmulation {
        if job.floorplan_xdc.is_some() {
            return link_error("hardware emulation has no implementation step for a floorplan XDC");
        }
        aie_link::xsa(output)
    } else if aie.is_some() || job.versal {
        let stem = output
            .file_stem()
            .ok_or_else(|| XilinxError::VitisLink("xclbin path has no file stem".into()))?;
        job.artifacts_dir().join(format!("{stem}.xsa"))
    } else {
        return Ok(None);
    };
    Ok(Some(XsaLink { path, aie }))
}

/// Common target selection for both XO and graph-only links and packages.
pub(super) fn vpp(program: &str, action: &str, emulation: bool) -> ToolInvocation {
    ToolInvocation::new(program)
        .arg(action)
        .option("--target", if emulation { "hw_emu" } else { "hw" })
}

fn invocation(job: &VitisLinkJob, action: &str, output: &Utf8Path) -> ToolInvocation {
    let emulation = job.mode == VitisLinkMode::HardwareEmulation;
    let mut inv = vpp(&job.vpp, action, emulation).with_cwd_and_home(&job.work_dir);
    let artifacts = job.artifacts_dir();
    let outside = job.mode != VitisLinkMode::PostRouteTiming && !output.starts_with(&artifacts);
    inv.downloads.push(artifacts);
    // A timing-only output is always below the downloaded artifacts.
    if outside {
        inv.downloads.push(output.to_path_buf());
    }
    inv
}

fn aie_sidecars(xo: &Path) -> std::result::Result<[PathBuf; 3], &'static str> {
    let parent = xo.parent().ok_or("XO path has no parent directory")?;
    let stem = xo.file_stem().ok_or("XO path has no file stem")?;
    // Append to the literal stem: replacing the extension of "..xo"
    // can otherwise produce the parent directory "..".
    Ok([".libadf.a", ".aie.cfg", ".aie_control.xo"].map(|suffix| {
        let mut name = stem.to_owned();
        name.push(suffix);
        parent.join(name)
    }))
}

// Cleanup must not unlink the package or any symlink needed to reach it.
// Publication has resolved the final entry even if the XO is still dangling.
pub(super) fn check_xo_sidecars(xo: &Utf8Path, destination: &Path) -> Result<()> {
    let mut files = LinkFiles::new(XilinxError::XoRedaction);
    files.protect_links(xo.as_std_path())?;
    files.reserve(destination, "XO")?;
    for path in aie_sidecars(&std::path::absolute(xo)?).map_err(std::io::Error::other)? {
        files.reserve(&path, "XO sidecar")?;
    }
    Ok(())
}

/// Clear the previous graph and controller after publishing a new XO.
/// Return the graph, connectivity and PL controller paths the linker reads.
pub fn reset_aie_sidecars(xo: &Path) -> std::io::Result<[PathBuf; 3]> {
    let paths = aie_sidecars(xo).map_err(std::io::Error::other)?;
    for path in &paths {
        remove_stale_output(path)?;
    }
    Ok(paths)
}

fn aie_inputs(job: &VitisLinkJob, files: &mut LinkFiles) -> Result<Option<AieInputs>> {
    let [libadf, config, controller] = aie_sidecars(job.xo.as_std_path())
        .map_err(|message| XilinxError::VitisLink(message.into()))?
        .map(crate::util::utf8);
    let required = super::aie::pl_control::required(&job.platform);
    let (graph, control) = match job.mode {
        VitisLinkMode::Full | VitisLinkMode::PostRouteTiming => (false, false),
        VitisLinkMode::WithAie { pl_control } => (true, required || pl_control),
        VitisLinkMode::HardwareEmulation if required => {
            return link_error(
                "AI Engine hardware emulation requires an embedded platform with host graph control",
            );
        }
        VitisLinkMode::HardwareEmulation => (true, false),
    };
    let mut check = |path: &Utf8Path, expected, label| {
        if expected {
            files.input(path, label)?;
        } else if path.try_exists()? {
            return link_error(format!("unexpected {label} beside this XO: `{path}`"));
        }
        Ok(())
    };
    check(&libadf, graph, "AI Engine graph (`<name>.libadf.a`)")?;
    check(&config, graph, "AI Engine connectivity (`<name>.aie.cfg`)")?;
    check(
        &controller,
        control,
        "AI Engine PL control (`<name>.aie_control.xo`)",
    )?;
    Ok(graph.then_some(AieInputs {
        libadf,
        config,
        pl_control: control.then_some(controller),
    }))
}

/// XO links and placement sweeps pass an installed name to v++.
/// The tools run in their own directories, possibly on another host.
#[must_use]
pub fn is_platform_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.trim() == name
        && !name.contains(['/', '\\', '\0'])
        && !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("xpfm"))
}

fn link_error<T>(detail: impl Into<String>) -> Result<T> {
    Err(XilinxError::VitisLink(detail.into()))
}

/// The post-route hook: the timing summary, and the clock that reaches the
/// compute unit's `ap_clk`. A platform clock may run at the kernel's
/// frequency (the U250 shell's DDR reference clock is 300 MHz), so only the
/// netlist names the kernel clock reliably.
fn final_timing_tcl(kernel_name: &str) -> String {
    format!(
        "set artifact_dir [file dirname [file normalize [info script]]]\n\
report_timing_summary -file [file join $artifact_dir {TIMING_REPORT_NAME}]\n\
catch {{\n\
  set cells [get_cells -quiet -hierarchical -filter {{NAME =~ */{kernel_name}}}]\n\
  set pins [get_pins -quiet -of_objects $cells -filter {{REF_PIN_NAME == ap_clk}}]\n\
  set file [open [file join $artifact_dir {KERNEL_CLOCK_NAME}] w]\n\
  puts $file [join [get_clocks -quiet -of_objects $pins] \"\\n\"]\n\
  close $file\n\
}}\n"
    )
}

/// The clock the hook found at the compute unit's `ap_clk`, if exactly one.
fn hooked_kernel_clock(path: &Utf8Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs_err::read_to_string(path)?;
    let mut clocks = text
        .lines()
        .map(str::trim)
        .filter(|clock| !clock.is_empty());
    Ok(match (clocks.next(), clocks.next()) {
        (Some(clock), None) => Some(clock.to_owned()),
        _ => None,
    })
}

pub(super) fn vivado_args(inv: ToolInvocation, emulation: bool, jobs: u32) -> ToolInvocation {
    if emulation {
        inv.arg(XSIM_CLANG)
    } else {
        inv.option("--vivado.synth.jobs", jobs.to_string())
    }
}

fn run_link(
    runner: &dyn ToolRunner,
    job: &VitisLinkJob,
    xsa: Option<&XsaLink>,
    timing_dir: &Utf8Path,
) -> Result<ToolOutput> {
    let emulation = job.mode == VitisLinkMode::HardwareEmulation;
    let output = xsa.map_or(&job.output_xclbin, |target| &target.path);
    let aie = xsa.and_then(|target| target.aie.as_ref());
    let mut inv = invocation(job, "--link", output).arg("--save-temps");
    if job.mode == VitisLinkMode::PostRouteTiming {
        inv = inv.option("--to_step", "vpl.impl.post_route_phys_opt_design");
    }
    inv = inv
        .option("--platform", job.platform.clone())
        .option("--output", ToolValue::path(output))
        .option("--report_dir", ToolValue::path(job.report_dir()))
        .option("--log_dir", ToolValue::path(job.log_dir()))
        .option("--temp_dir", ToolValue::path(job.temp_dir()));
    if !emulation {
        inv = inv.option("--optimize", "3");
    }
    // On Versal, `--kernel_frequency` 300 lands at 303.03 MHz, which the
    // timing summary then lacks; the default-clock flag lands on target.
    let versal = xsa.is_some();
    if versal {
        let hz = requested_hz(job.target_mhz);
        inv = inv.option("--clock.defaultFreqHz", hz.to_string());
    } else {
        inv = inv.option("--kernel_frequency", job.target_mhz.to_string());
    }
    let kernel = &job.kernel_name;
    inv = inv.option("--connectivity.nk", format!("{kernel}:1:{kernel}"));
    inv = vivado_args(inv, emulation, job.vivado_threads);
    if !emulation {
        for (key, value) in impl_step_props(versal) {
            inv = inv.arg(format!("--vivado.prop=run.impl_1.STEPS.{key}={value}"));
        }
    }
    let aie_config = aie.map(|inputs| &inputs.config);
    for config in aie_config.into_iter().chain(&job.connectivity_config) {
        inv = inv.option("--config", ToolValue::path(config));
    }
    if let Some(xdc) = &job.floorplan_xdc {
        inv = inv.arg(ToolValue::prefixed_path(
            "--vivado.prop=run.impl_1.STEPS.OPT_DESIGN.TCL.PRE=",
            xdc,
        ));
    }
    inv.uploads.push(job.xo.clone());
    if !emulation {
        let hook = stage_file(
            timing_dir.join(FINAL_TIMING_HOOK_NAME),
            final_timing_tcl(&job.kernel_name).as_bytes(),
        )?;
        inv = inv.input_arg(ToolValue::prefixed_path(
            "--vivado.prop=run.impl_1.STEPS.POST_ROUTE_PHYS_OPT_DESIGN.TCL.POST=",
            hook,
        ));
    }
    inv = inv.arg(ToolValue::path(&job.xo));
    inv.uploads.extend(job.floorplan_xdc.clone());
    inv.uploads.extend(job.connectivity_config.clone());
    if let Some(aie) = aie {
        if let Some(control) = &aie.pl_control {
            inv = inv.arg(ToolValue::path(control));
        }
        inv = inv.input_arg(ToolValue::path(&aie.libadf));
        inv.uploads.push(aie.config.clone());
        inv.uploads.extend(aie.pl_control.clone());
    }
    let mut link = super::run_checked(runner, &inv)?;
    if job.mode == VitisLinkMode::PostRouteTiming {
        return Ok(link);
    }
    if !output.is_file() {
        return link_error(format!(
            "v++ --link exited successfully but did not produce `{output}`"
        ));
    }
    if let Some(target) = xsa {
        let package = super::run_checked(runner, &build_package_invocation(job, target))?;
        validate_input(
            &job.output_xclbin,
            "packaged xclbin",
            XilinxError::VitisLink,
        )?;
        append_tool_text(&mut link.stdout, &package.stdout);
        append_tool_text(&mut link.stderr, &package.stderr);
    }
    Ok(link)
}

/// Check physical overlap before removing old products. A project can
/// still be absent under a symlink into the downloaded tree.
fn check_project(job: &VitisLinkJob, temp: &Utf8Path) -> Result<()> {
    let exists = temp.try_exists()? || temp.is_symlink();
    let project = fs_err::canonicalize(if exists { temp } else { &job.work_dir })?;
    for dir in [job.artifacts_dir(), job.report_dir(), job.log_dir()] {
        let resolved = fs_err::canonicalize(&dir)?;
        if project.starts_with(&resolved) || (exists && resolved.starts_with(&project)) {
            return link_error(format!(
                "Vitis project `{temp}` overlaps downloaded directory `{dir}`"
            ));
        }
    }
    Ok(())
}

fn build_package_invocation(job: &VitisLinkJob, target: &XsaLink) -> ToolInvocation {
    let aie = target.aie.as_ref();
    let mut inv = invocation(job, "--package", &job.output_xclbin)
        .option("--platform", job.platform.clone())
        .arg("--save-temps")
        .option("--temp_dir", ToolValue::path(job.package_project()));
    if job.mode == VitisLinkMode::HardwareEmulation {
        inv = aie_link::sd_package(inv, &job.work_dir);
    } else if aie.is_some() {
        // XRT or the PL controller starts the graph after setting its
        // runtime parameters. Otherwise the PDI enables the cores on load.
        inv = inv.arg("--package.defer_aie_run");
    }
    inv = inv
        .option("--output", ToolValue::path(&job.output_xclbin))
        .input_arg(ToolValue::path(&target.path));
    if let Some(aie) = aie {
        inv = inv.input_arg(ToolValue::path(&aie.libadf));
    }
    inv
}

/// A logical name shared by several arguments cannot be used in `sp`.
///
/// For example, v++ renames both memory `x[0]` and scalar `x_0`, leaving
/// only the packaged physical port addressable by the linker. Physical port
/// names also take precedence over argument names.
fn linked_config(job: &VitisLinkJob, text: &str) -> Result<String> {
    let file = fs_err::File::open(&job.xo)?;
    let mut archive = crate::open_archive(&file)?;
    let Some(index) = archive
        .index_for_name("kernel.xml")
        .or_else(|| archive.index_for_name(&format!("{}/kernel.xml", job.kernel_name)))
    else {
        return Ok(crate::connectivity::vitis_link_config(text));
    };
    let xml = std::io::read_to_string(archive.by_index(index)?)?;
    let doc: super::KernelDocument = quick_xml::de::from_str(&xml)
        .map_err(|error| XilinxError::VitisLink(format!("cannot parse XO kernel.xml: {error}")))?;
    if doc.kernel.name != job.kernel_name {
        return Ok(crate::connectivity::vitis_link_config(text));
    }
    let args = &doc.kernel.args.args;
    let mut masters = BTreeMap::<&str, _>::new();
    for arg in args.iter().filter(|arg| arg.address_qualifier == 1) {
        let (first, _) = masters.entry(&arg.name).or_insert((arg, 0usize));
        if first.port != arg.port {
            return link_error(format!(
                "kernel argument `{}` names both `{}` and `{}`",
                arg.name, first.port, arg.port
            ));
        }
    }
    let ports = doc.kernel.ports.ports.iter().map(|port| &port.name);
    for name in args.iter().map(|arg| &arg.name).chain(ports) {
        if let Some((_, count)) = masters.get_mut(name.as_ref()) {
            *count += 1;
        }
    }
    drop(doc.kernel.ports);
    let physical = |kernel: &str, source: &str, flat: &str| {
        if kernel != job.kernel_name {
            return None;
        }
        let &(arg, count) = job
            .memory_aliases
            .get(source)
            .and_then(|alias| masters.get(alias.as_str()))
            .or_else(|| masters.get(flat))?;
        Some(if count > 1 {
            arg.port.as_ref()
        } else {
            arg.name.as_ref()
        })
    };
    Ok(crate::connectivity::rewrite_vitis_sp(text, physical))
}

/// Run one link and return the routed kernel timing if implemented.
pub fn run_vitis_link(runner: &dyn ToolRunner, source: &VitisLinkJob) -> Result<LinkOutput> {
    let mut job = prepare_job(source)?;
    let mut files = LinkFiles::new(XilinxError::VitisLink);
    let xsa = xsa_link(&job, &mut files)?;
    files.input(&source.xo, "XO")?;
    for (path, label) in [
        (&mut job.floorplan_xdc, "floorplan XDC"),
        (&mut job.connectivity_config, "connectivity config"),
    ] {
        if let Some(input) = path {
            *input = files.input(input, label)?;
        }
    }

    let output_parent = job
        .output_xclbin
        .parent()
        .ok_or_else(|| XilinxError::VitisLink("xclbin path has no parent directory".into()))?;
    fs_err::create_dir_all(output_parent)?;
    fs_err::create_dir_all(job.report_dir())?;
    fs_err::create_dir_all(job.log_dir())?;
    check_project(&job, &job.temp_dir())?;
    if xsa.is_some() && job.mode != VitisLinkMode::PostRouteTiming {
        check_project(&job, &job.package_project())?;
    }
    if job.mode == VitisLinkMode::PostRouteTiming
        && !fs_err::canonicalize(output_parent)?
            .starts_with(fs_err::canonicalize(job.artifacts_dir())?)
    {
        return link_error(format!(
            "post-route timing output `{}` escapes the artifacts directory",
            job.output_xclbin
        ));
    }
    let products =
        std::iter::once(&job.output_xclbin).chain(xsa.as_ref().map(|target| &target.path));
    for path in products.clone() {
        files.output(path)?;
    }

    let config_stage;
    if let Some(config) = &job.connectivity_config {
        let text = fs_err::read_to_string(config)?;
        let linked = linked_config(&job, &text)?;
        if linked != text {
            config_stage = files.scratch(&job.work_dir, &[LINK_CONFIG_NAME])?;
            job.connectivity_config = Some(stage_file(
                config_stage.0.join(LINK_CONFIG_NAME),
                linked.as_bytes(),
            )?);
        }
    }
    // The hook writes its two products relative to its own location.
    let (timing_dir, staging) = files.scratch(
        &job.artifacts_dir(),
        &[
            FINAL_TIMING_HOOK_NAME,
            TIMING_REPORT_NAME,
            KERNEL_CLOCK_NAME,
        ],
    )?;
    let timing_report = timing_dir.join(TIMING_REPORT_NAME);
    let kernel_clock = timing_dir.join(KERNEL_CLOCK_NAME);
    for path in products.chain([&timing_report, &kernel_clock]) {
        remove_stale_output(path)?;
    }
    let link = run_link(runner, &job, xsa.as_ref(), &timing_dir)?;
    let (recorded_mhz, timing) = if job.mode == VitisLinkMode::HardwareEmulation {
        (f64::from(job.target_mhz), None)
    } else {
        let (mhz, timing) = routed_timing(job.target_mhz, timing_report, &kernel_clock)?;
        // The caller may publish the report after the link returns.
        if let Some(dir) = staging {
            let location = dir.keep();
            log::debug!("Vitis timing artifacts in {}", location.display());
        }
        (mhz, Some(timing))
    };
    Ok(LinkOutput {
        requested_mhz: job.target_mhz,
        bitstream: job.output_xclbin,
        recorded_mhz,
        timing,
        stdout: link.stdout,
        stderr: link.stderr,
    })
}

fn routed_timing(
    target_mhz: u32,
    report: Utf8PathBuf,
    kernel_clock: &Utf8Path,
) -> Result<(f64, RoutedTiming)> {
    if !report.is_file() {
        return link_error(format!(
            "v++ exited successfully but did not produce timing report `{report}`"
        ));
    }
    let timing_text = fs_err::read_to_string(&report)?;
    let kernel = match hooked_kernel_clock(kernel_clock)? {
        Some(clock) => TimingSummary::named(&timing_text, &clock)?.kernel,
        None => parse_kernel_timing_summary(&timing_text, target_mhz)?,
    };
    // A kernel clock that misses timing is scaled down by v++ to what the
    // routed design achieves, and the xclbin records that clock.
    let recorded_mhz = kernel.fmax_mhz.min(f64::from(target_mhz));
    if recorded_mhz < f64::from(target_mhz) {
        log::warn!(
            "Vitis routed kernel timing did not meet {} MHz (WNS {:.3} ns); v++ scales the \
             kernel clock down to about {recorded_mhz:.1} MHz",
            target_mhz,
            kernel.wns_ns,
        );
    }

    Ok((recorded_mhz, RoutedTiming { kernel, report }))
}

fn append_tool_text(first: &mut String, second: &str) {
    if !first.is_empty() && !second.is_empty() {
        first.push('\n');
    }
    first.push_str(second);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::process::{MockToolRunner, ToolOutput};

    struct Fixture {
        _temp: tempfile::TempDir,
        job: VitisLinkJob,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = crate::util::utf8(temp.path());
            let work = root.join("work");
            let artifacts = work.join("artifacts");
            let xo = root.join("kernel.xo");
            let xdc = root.join("floorplan.xdc");
            let config = root.join("connectivity.ini");
            crate::util::write_xo(&xo, &[]);
            fs_err::write(&xdc, b"xdc").expect("write XDC");
            fs_err::write(&config, b"config").expect("write config");
            let job = VitisLinkJob::builder()
                .kernel_name("Top".into())
                .xo(xo)
                .platform("xilinx_test_platform".into())
                .target_mhz(300)
                .work_dir(work)
                .output_xclbin(artifacts.join("Top.xclbin"))
                .mode(VitisLinkMode::PostRouteTiming)
                .floorplan_xdc(Some(xdc))
                .connectivity_config(Some(config))
                .build();
            Self { _temp: temp, job }
        }

        fn timing_report(&self) -> Utf8PathBuf {
            self.job.artifacts_dir().join(TIMING_REPORT_NAME)
        }

        fn run_post_route(&self) -> (LinkOutput, Vec<ToolInvocation>) {
            let runner = MockToolRunner::new();
            runner.push_exit("v++", 0, "linked", "warning");
            runner.attach_download(self.timing_report(), timing_report());
            let output = run_vitis_link(&runner, &self.job).expect("link succeeds");
            (output, runner.calls())
        }

        fn add_graph(&self) -> (Utf8PathBuf, Utf8PathBuf) {
            let libadf = self.job.xo.with_extension("libadf.a");
            let config = self.job.xo.with_extension("aie.cfg");
            fs_err::write(&libadf, b"adf").expect("write libadf");
            fs_err::write(&config, b"aie config").expect("write AIE config");
            (libadf, config)
        }

        fn run_xsa(
            &self,
            [link, package]: [&str; 2],
            xclbin: &[u8],
        ) -> (LinkOutput, Vec<ToolInvocation>, Utf8PathBuf) {
            let xsa = self.job.output_xclbin.with_extension("xsa");
            let runner = MockToolRunner::new();
            runner.push_exit("v++", 0, link, "");
            runner.attach_download(&xsa, b"xsa");
            runner.attach_download(self.timing_report(), timing_report());
            runner.push_exit("v++", 0, package, "");
            runner.attach_download(&self.job.output_xclbin, xclbin);
            let output = run_vitis_link(&runner, &self.job).expect("full XSA link succeeds");
            let calls = runner.calls();
            assert_eq!(calls.len(), 2);
            assert_versal_link(&calls[0].local_args(), &xsa);
            (output, calls, xsa)
        }

        fn rejected(&self, reason: &str) -> XilinxError {
            let runner = MockToolRunner::new();
            let error = run_vitis_link(&runner, &self.job).expect_err(reason);
            assert!(runner.calls().is_empty());
            error
        }
    }

    fn timing_report() -> Vec<u8> {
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
ap_clk             -0.100       -1.000

"
        .to_vec()
    }

    #[test]
    fn conservative_frequency_conversion_never_rounds_up() {
        for (ps, expected) in [(1, 1_000_000), (2500, 400), (3325, 300), (1_000_000, 1)] {
            assert_eq!(
                target_frequency_mhz(ClockPeriod::from_picoseconds(ps)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn frequency_conversion_rejects_zero_and_sub_megahertz_clocks() {
        for ps in [0, 1_000_001, u64::MAX] {
            target_frequency_mhz(ClockPeriod::from_picoseconds(ps))
                .expect_err("unsupported period");
        }
    }

    #[test]
    fn run_builds_exact_direct_invocation_and_transfer_contract() {
        let mut fixture = Fixture::new();
        fixture.job.work_dir.push("moved");
        fixture.job.output_xclbin = fixture.job.artifacts_dir().join("Top.xclbin");
        let (output, calls) = fixture.run_post_route();
        assert_eq!(output.stdout, "linked");
        assert_eq!(output.stderr, "warning");
        assert_eq!(
            output.timing.expect("timing").report,
            fixture.timing_report()
        );
        assert!(!fixture.job.output_xclbin.exists());

        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        let hook = fixture
            .job
            .output_xclbin
            .parent()
            .unwrap()
            .join(FINAL_TIMING_HOOK_NAME);
        assert_eq!(call.program, "v++");
        assert_eq!(
            call.local_args(),
            vec![
                "--link",
                "--target",
                "hw",
                "--save-temps",
                "--to_step",
                "vpl.impl.post_route_phys_opt_design",
                "--platform",
                "xilinx_test_platform",
                "--output",
                fixture.job.output_xclbin.as_str(),
                "--report_dir",
                fixture.job.report_dir().as_str(),
                "--log_dir",
                fixture.job.log_dir().as_str(),
                "--temp_dir",
                fixture.job.temp_dir().as_str(),
                "--optimize",
                "3",
                "--kernel_frequency",
                "300",
                "--connectivity.nk",
                "Top:1:Top",
                "--vivado.synth.jobs",
                "2",
                "--vivado.prop=run.impl_1.STEPS.PHYS_OPT_DESIGN.IS_ENABLED=1",
                "--vivado.prop=run.impl_1.STEPS.POST_ROUTE_PHYS_OPT_DESIGN.IS_ENABLED=1",
                "--vivado.prop=run.impl_1.STEPS.OPT_DESIGN.ARGS.DIRECTIVE=Explore",
                "--vivado.prop=run.impl_1.STEPS.PLACE_DESIGN.ARGS.DIRECTIVE=EarlyBlockPlacement",
                "--vivado.prop=run.impl_1.STEPS.PHYS_OPT_DESIGN.ARGS.DIRECTIVE=Explore",
                "--vivado.prop=run.impl_1.STEPS.ROUTE_DESIGN.ARGS.DIRECTIVE=Explore",
                "--config",
                fixture.job.connectivity_config.as_ref().unwrap().as_str(),
                &format!(
                    "--vivado.prop=run.impl_1.STEPS.OPT_DESIGN.TCL.PRE={}",
                    fixture.job.floorplan_xdc.as_ref().unwrap()
                ),
                &format!(
                    "--vivado.prop=run.impl_1.STEPS.POST_ROUTE_PHYS_OPT_DESIGN.TCL.POST={hook}"
                ),
                fixture.job.xo.as_str(),
            ]
        );
        assert!(!call
            .local_args()
            .iter()
            .any(|arg| arg.contains("WRITE_BITSTREAM")));
        assert_eq!(call.cwd.as_ref(), Some(&fixture.job.work_dir));
        assert_eq!(
            call.env.get("HOME").map(ToString::to_string),
            Some(fixture.job.work_dir.as_str().to_string())
        );
        assert_eq!(
            call.uploads,
            vec![
                fixture.job.xo.clone(),
                hook.clone(),
                fixture.job.floorplan_xdc.clone().unwrap(),
                fixture.job.connectivity_config.clone().unwrap(),
            ]
        );
        assert_eq!(call.downloads, vec![fixture.job.artifacts_dir()]);
        assert!(!call.downloads.contains(&fixture.job.temp_dir()));

        let hook_text = fs_err::read_to_string(hook).expect("read hook");
        assert!(hook_text.contains("[info script]"));
        assert!(hook_text.contains("timing_summary.rpt"));
        assert!(!hook_text.contains(fixture.job.work_dir.as_str()));
    }

    #[test]
    fn full_link_omits_to_step_and_requires_the_xclbin() {
        let mut fixture = Fixture::new();
        fixture.job.mode = VitisLinkMode::Full;
        fixture.job.vpp = "custom-vpp".into();
        fixture.job.output_xclbin = fixture
            .job
            .work_dir
            .parent()
            .expect("work parent")
            .join("published/Top.xclbin");
        let runner = MockToolRunner::new();
        runner.push_ok("custom-vpp", ToolOutput::default());
        runner.attach_download(&fixture.job.output_xclbin, b"xclbin".to_vec());
        runner.attach_download(fixture.timing_report(), timing_report());

        let output = run_vitis_link(&runner, &fixture.job).expect("full link succeeds");

        assert_eq!(output.bitstream, fixture.job.output_xclbin);
        // WNS -0.100 ns on the 3.333 ns kernel period: v++ scales the clock
        // to 1000 / 3.433 MHz, and that is what the xclbin runs at.
        assert_eq!(output.requested_mhz, 300);
        assert!((output.recorded_mhz - 1000.0 / 3.433).abs() < 1e-9);
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "custom-vpp");
        assert!(!calls[0].local_args().iter().any(|arg| arg == "--to_step"));
        assert!(calls[0].downloads.contains(&fixture.job.output_xclbin));
        assert_eq!(
            output.timing.expect("timing").report,
            fixture.timing_report()
        );
    }

    fn assert_versal_link(link_args: &[String], xsa: &Utf8Path) {
        assert!(link_args
            .windows(2)
            .any(|args| args == ["--output", xsa.as_str()]));
        assert!(link_args
            .windows(2)
            .any(|args| args == ["--clock.defaultFreqHz", "300000000"]));
        assert!(!link_args.iter().any(|arg| arg == "--kernel_frequency"));
        assert!(link_args.iter().any(|arg| {
            arg == "--vivado.prop=run.impl_1.STEPS.PLACE_DESIGN.ARGS.DIRECTIVE=Explore"
        }));
    }

    /// v++ makes an `.xsa` for any design on a Versal platform ("[v++
    /// 82-4223] Output file type of .xsa is required"), and packages a
    /// PL-only one with no graph to add or start; its kernel clock is set
    /// as an AI Engine link sets it.
    #[test]
    fn versal_pl_link_produces_xsa_then_packages_xclbin() {
        let mut fixture = Fixture::new();
        fixture.job.versal = true;
        fixture.job.mode = VitisLinkMode::Full;
        let (_, calls, xsa) = fixture.run_xsa(["", ""], b"xclbin");

        let package_args = calls[1].local_args();
        assert_eq!(package_args[0], "--package");
        assert_eq!(package_args.last(), Some(&xsa.to_string()));
        assert!(!package_args.iter().any(|arg| arg.contains("defer_aie_run")));
    }

    #[test]
    fn aie_full_link_produces_xsa_then_packages_xclbin() {
        let mut fixture = Fixture::new();
        let (libadf, aie_config) = fixture.add_graph();
        fixture.job.mode = VitisLinkMode::Full;
        fixture.rejected("PL-only link must reject stale companions");
        fixture.job.mode = VitisLinkMode::WithAie { pl_control: false };
        let (output, calls, xsa) = fixture.run_xsa(["linked", "packaged"], b"xclbin");

        assert_eq!(output.stdout, "linked\npackaged");
        let link_args = calls[0].local_args();
        assert!(link_args
            .windows(2)
            .any(|args| args == ["--link", "--target"]));
        assert!(!link_args.iter().any(|arg| arg == "--to_step"));
        assert!(link_args
            .windows(2)
            .any(|args| args == ["--config", aie_config.as_str()]));
        assert_eq!(link_args.last(), Some(&libadf.to_string()));
        let package_args = calls[1].local_args();
        assert_eq!(package_args[0], "--package");
        assert!(package_args
            .windows(2)
            .any(|args| args == ["--output", fixture.job.output_xclbin.as_str()]));
        assert!(package_args.contains(&xsa.to_string()));
        assert!(package_args.contains(&libadf.to_string()));
        assert!(!package_args.iter().any(|arg| arg.contains("boot_mode")));
        assert!(!package_args.iter().any(|arg| arg.contains("kernel_image")));
        assert!(!package_args.iter().any(|arg| arg.contains("rootfs")));
        assert!(!package_args.iter().any(|arg| arg.contains("sd_file")));
        assert!(package_args
            .iter()
            .any(|arg| arg == "--package.defer_aie_run"));
    }

    #[test]
    fn embedded_emulation_returns_the_xsa_across_tool_hosts_without_routed_timing() {
        let mut fixture = Fixture::new();
        let job = &mut fixture.job;
        job.mode = VitisLinkMode::HardwareEmulation;
        job.floorplan_xdc = None;
        job.output_xclbin = job.xo.with_extension("hw_emu.xclbin");
        let xsa = job.xo.with_extension("hw_emu.xsa");
        let runner = MockToolRunner::new();
        run_vitis_link(&runner, job).expect_err("a hybrid-only build has no graph");
        assert!(runner.calls().is_empty());
        fs_err::write(job.xo.with_extension("libadf.a"), "adf").expect("graph");
        fs_err::write(job.xo.with_extension("aie.cfg"), "config").expect("config");
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(&xsa, b"xsa".to_vec());
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(&job.output_xclbin, b"xclbin".to_vec());

        let output = run_vitis_link(&runner, job).expect("emulate");
        assert!(output.timing.is_none());
        let calls = runner.calls();
        assert!(calls[0].downloads.contains(&xsa));
        assert!(calls[1].uploads.contains(&xsa));
        assert!(calls[1].downloads.contains(&job.output_xclbin));
        assert!(calls[0].local_args().contains(&XSIM_CLANG.to_string()));
        assert!(calls[1]
            .local_args()
            .iter()
            .any(|arg| arg == "--package.defer_aie_run"));
        for call in calls {
            let args = call.local_args();
            assert!(args.windows(2).any(|args| args == ["--target", "hw_emu"]));
            assert!(!args.iter().any(|arg| arg.contains("impl_1")));
            assert!(!call
                .uploads
                .iter()
                .any(|path| path.ends_with(FINAL_TIMING_HOOK_NAME)));
        }
    }

    #[test]
    fn pl_control_is_linked_and_uploaded_with_aie_inputs() {
        let mut fixture = Fixture::new();
        fixture.add_graph();
        let control = fixture.job.xo.with_extension("aie_control.xo");
        fs_err::write(&control, b"PL control").expect("write PL control");
        fixture.job.mode = VitisLinkMode::WithAie { pl_control: false };
        fixture.rejected("host graph control cannot use a stale controller");
        fixture.job.mode = VitisLinkMode::WithAie { pl_control: true };
        let (_, calls, _) = fixture.run_xsa(["", ""], b"controlled");

        let link_args = calls[0].local_args();
        assert!(link_args
            .windows(2)
            .any(|args| args == [fixture.job.xo.as_str(), control.as_str()]));
        assert!(calls[0].uploads.contains(&control));
        let package_args = calls[1].local_args();
        assert!(package_args
            .windows(2)
            .any(|args| args == ["--output", fixture.job.output_xclbin.as_str()]));
        assert!(package_args
            .iter()
            .any(|arg| arg == "--package.defer_aie_run"));
    }

    #[test]
    fn incomplete_aie_sidecars_fail_before_invocation() {
        let mut fixture = Fixture::new();
        #[cfg(unix)]
        {
            use std::os::unix::{ffi::OsStrExt, fs::symlink};

            // Both the directory alias and the XO link select the sidecars.
            let native = fixture
                .job
                .xo
                .as_std_path()
                .with_extension(std::ffi::OsStr::from_bytes(b"\xff"));
            fs_err::create_dir(&native).unwrap();
            let alias = fixture.job.xo.with_extension("alias");
            symlink(native, &alias).unwrap();
            let path = alias.join("kernel.xo");
            symlink(&fixture.job.xo, &path).unwrap();
            fixture.job.xo = crate::relative::from_cwd(&path);
        }
        fixture.job.mode = VitisLinkMode::WithAie { pl_control: false };
        let output = &fixture.job.output_xclbin;
        fs_err::create_dir_all(output.parent().unwrap()).unwrap();
        fs_err::write(output, b"previous").unwrap();
        let error = fixture.rejected("both companions missing");
        assert!(error.to_string().contains("kernel.libadf.a"));
        assert_eq!(fs_err::read(output).unwrap(), b"previous");
        let libadf = fixture.job.xo.with_extension("libadf.a");
        fs_err::write(libadf, b"adf").expect("write libadf");
        let runner = MockToolRunner::new();
        let error = run_vitis_link(&runner, &fixture.job).expect_err("missing AIE config");
        assert!(error.to_string().contains("kernel.aie.cfg"));
        fixture.job.platform = "xilinx_vck5000_gen4x8_qdma_2_202220_1".into();
        fs_err::write(fixture.job.xo.with_extension("aie.cfg"), b"config").expect("write config");
        let error = run_vitis_link(&runner, &fixture.job).expect_err("missing PL controller");
        assert!(error.to_string().contains("kernel.aie_control.xo"));
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn optional_hooks_are_omitted_from_args_and_uploads() {
        let mut fixture = Fixture::new();
        fixture.job.floorplan_xdc = None;
        fixture.job.connectivity_config = None;
        let (_, calls) = fixture.run_post_route();
        let call = &calls[0];
        assert!(!call.local_args().iter().any(|arg| arg == "--config"));
        assert!(!call
            .local_args()
            .iter()
            .any(|arg| arg.contains("OPT_DESIGN.TCL.PRE")));
        assert_eq!(call.uploads.len(), 2);
    }

    #[test]
    fn generated_config_and_timing_files_preserve_inputs_at_their_usual_paths() {
        struct Timing;
        impl ToolRunner for Timing {
            fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
                let hook = inv
                    .uploads
                    .iter()
                    .find(|p| p.ends_with(FINAL_TIMING_HOOK_NAME))
                    .unwrap();
                fs_err::write(hook.with_file_name(TIMING_REPORT_NAME), timing_report())?;
                Ok(ToolOutput::default())
            }
        }

        let mut fixture = Fixture::new();
        let config = fixture.timing_report();
        let xdc = fixture.job.work_dir.join(LINK_CONFIG_NAME);
        fs_err::create_dir_all(fixture.job.artifacts_dir()).unwrap();
        #[cfg(unix)]
        let config = {
            // The timing report name is an intermediate link in the caller's path.
            let alias = fixture.job.work_dir.join("user.ini");
            std::os::unix::fs::symlink("../../connectivity.ini", &config).unwrap();
            std::os::unix::fs::symlink("artifacts/timing_summary.rpt", &alias).unwrap();
            alias
        };
        let original = "[connectivity]\nsp=Top.chan[0]:DDR\n";
        fs_err::write(&config, original).unwrap();
        fs_err::write(&xdc, "constraints").unwrap();
        fixture.job.connectivity_config = Some(config.clone());
        fixture.job.floorplan_xdc = Some(xdc.clone());

        let output = run_vitis_link(&Timing, &fixture.job).unwrap();
        assert_eq!(
            fs_err::read(output.timing.unwrap().report).unwrap(),
            timing_report()
        );
        assert_eq!(fs_err::read_to_string(&config).unwrap(), original);
        assert_eq!(fs_err::read_to_string(&xdc).unwrap(), "constraints");
    }

    #[test]
    fn conflicting_final_products_are_rejected_before_cleanup() {
        let mut fixture = Fixture::new();
        fixture.job.mode = VitisLinkMode::Full;
        fixture.job.versal = true;
        let output = fixture.job.output_xclbin.clone();
        let xsa = output.with_extension("xsa");
        fs_err::create_dir_all(fixture.job.artifacts_dir()).unwrap();
        fs_err::write(&output, "bitstream").unwrap();
        fs_err::write(&xsa, "archive").unwrap();
        for input in [&output, &xsa] {
            fixture.job.floorplan_xdc = Some(input.clone());
            let error = fixture.rejected("a final artifact would remove the XDC");
            assert!(error.to_string().contains(input.as_str()), "{error}");
            assert_eq!(fs_err::read_to_string(&output).unwrap(), "bitstream");
            assert_eq!(fs_err::read_to_string(&xsa).unwrap(), "archive");
        }
    }

    /// The floorplanner matches a `tapa::mmaps` channel as `chan[0]`, and the
    /// same file feeds the link, but v++ rejects that endpoint ("invalid port
    /// or argument name: chan[0]") and knows the kernel argument `chan_0`.
    #[test]
    fn link_distinguishes_direct_memory_from_numbered_channel() {
        let mut fixture = Fixture::new();
        let job = &mut fixture.job;
        let xml = include_str!("../../../testdata/slash/vadd-kernel.xml")
            .replace("VecAdd", "Top")
            .replace(r#"arg name="a""#, r#"arg name="data_0""#)
            .replace(r#"arg name="b""#, r#"arg name="data_0_tapa""#);
        let config = "[connectivity]\nsp=Top.data[0]:HBM[1]\nsp=Top.data_0:HBM[2]\n";
        let expected = "[connectivity]\nsp=Top.data_0:HBM[1]\nsp=Top.data_0_tapa:HBM[2]\n";
        // Only the source signature distinguishes a direct name from a lane.
        crate::util::write_xo(&job.xo, &[("kernel.xml", &xml)]);
        assert_eq!(
            linked_config(job, config).unwrap(),
            crate::connectivity::vitis_link_config(config)
        );
        job.memory_aliases
            .insert("data_0".into(), "data_0_tapa".into());
        assert_eq!(linked_config(job, config).unwrap(), expected);
    }

    #[test]
    fn link_respells_mmaps_channel_endpoints_for_vpp() {
        let fixture = Fixture::new();
        let config = fixture.job.connectivity_config.clone().expect("config");
        let xml = include_str!("../../../testdata/slash/vadd-kernel.xml")
            .replace("VecAdd", "Top")
            // The memory and scalar names collide after XML decoding.
            .replace(r#"arg name="a""#, r#"arg name="chan_&#48;""#)
            .replace(r#"arg name="b""#, r#"arg name="m_axi_a""#)
            .replace(r#"arg name="n""#, r#"arg name="chan_0""#);
        crate::util::write_xo(&fixture.job.xo, &[("Top/kernel.xml", &xml)]);
        fs_err::write(
            &config,
            "[connectivity]\nsp=Top.chan[1]:HBM[1]\nsp=Top.n:HBM[2]\n\
             sp=Top.chan[0]:DDR\nsp=Other.chan_0:DDR\nsp=Top.chan_0:DDR\n\
             sp=Top.m_axi_a:LPDDR\nsp=Top.m_axi_c:DDR\n",
        )
        .expect("write config");
        let original = fs_err::read(&config).unwrap();
        let linked = fixture.job.work_dir.join(LINK_CONFIG_NAME);
        fs_err::create_dir_all(fixture.job.artifacts_dir()).unwrap();
        fs_err::hard_link(&config, &linked).unwrap();
        fs_err::hard_link(
            &config,
            fixture.job.artifacts_dir().join(FINAL_TIMING_HOOK_NAME),
        )
        .unwrap();
        let (_, calls) = fixture.run_post_route();

        assert_eq!(fs_err::read(&config).unwrap(), original);
        let call = &calls[0];
        let args = call.local_args();
        let pos = args
            .iter()
            .position(|arg| arg == "--config")
            .expect("--config");
        assert_eq!(args[pos + 1], linked.as_str());
        assert!(call.uploads.contains(&linked));
        assert_eq!(
            fs_err::read_to_string(&linked).expect("linked config"),
            "[connectivity]\nsp=Top.chan_1:HBM[1]\nsp=Top.n:HBM[2]\n\
             sp=Top.m_axi_a:DDR\nsp=Other.chan_0:DDR\nsp=Top.m_axi_a:DDR\n\
             sp=Top.m_axi_b:LPDDR\nsp=Top.m_axi_c:DDR\n"
        );
    }

    #[test]
    fn vivado_threads_defaults_to_two_and_is_forwarded_to_synth_jobs() {
        for (threads, expected) in [(None, "2"), (Some(4), "4")] {
            let mut fixture = Fixture::new();
            if let Some(threads) = threads {
                fixture.job.vivado_threads = threads;
            }
            let (_, calls) = fixture.run_post_route();
            let args = calls[0].local_args();
            let pos = args
                .iter()
                .position(|arg| *arg == "--vivado.synth.jobs")
                .expect("--vivado.synth.jobs is emitted");
            assert_eq!(args[pos + 1], expected);
        }
    }

    #[test]
    fn rejects_zero_vivado_threads_before_invocation() {
        let mut fixture = Fixture::new();
        fixture.job.vivado_threads = 0;
        let error = fixture.rejected("zero threads must fail");
        assert!(error.to_string().contains("greater than zero"));
    }

    #[test]
    fn rejects_zero_target_before_invocation() {
        let mut fixture = Fixture::new();
        fixture.job.target_mhz = 0;
        let error = fixture.rejected("zero target must fail");
        assert!(matches!(error, XilinxError::InvalidFrequency(_)));
    }

    #[test]
    fn rejects_missing_inputs_before_invocation() {
        let mut fixture = Fixture::new();
        fixture.job.xo = fixture.job.work_dir.join("missing.xo");
        let error = fixture.rejected("missing XO must fail");
        assert!(matches!(error, XilinxError::VitisLink(_)));
    }

    #[test]
    fn rejects_platform_paths_and_non_xclbin_outputs_before_invocation() {
        for platform in [
            "/opt/platform.xpfm",
            "platforms/test",
            "test.xpfm",
            ".XpFm",
            "..",
            "board ",
            "a\0b",
        ] {
            let mut fixture = Fixture::new();
            fixture.job.platform = platform.to_string();
            let error = fixture.rejected("path must fail");
            assert!(error.to_string().contains("installed platform name"));
        }

        let mut fixture = Fixture::new();
        fixture.job.output_xclbin = fixture.job.artifacts_dir().join("Top.xsa");
        let error = fixture.rejected("non-xclbin output must fail");
        assert!(error.to_string().contains(".xclbin"));
    }

    #[test]
    fn stale_timing_report_is_removed_before_invocation() {
        let fixture = Fixture::new();
        fs_err::create_dir_all(fixture.job.artifacts_dir()).expect("create artifacts");
        fs_err::write(&fixture.job.output_xclbin, b"old xclbin").expect("seed xclbin");
        fs_err::write(fixture.timing_report(), b"old timing").expect("seed timing");
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());

        let error = run_vitis_link(&runner, &fixture.job).expect_err("stale output must not pass");
        assert!(error.to_string().contains("did not produce timing report"));
        assert!(!fixture.job.output_xclbin.exists());
        assert!(!fixture.timing_report().exists());
    }

    #[test]
    fn nonzero_exit_fails_even_with_a_parseable_timing_report() {
        let fixture = Fixture::new();
        let runner = MockToolRunner::new();
        runner.push_exit("v++", 7, "link phase context", "implementation failed");
        runner.attach_download(fixture.timing_report(), timing_report());
        let error = run_vitis_link(&runner, &fixture.job).expect_err("nonzero exit must fail");
        let XilinxError::ToolFailure {
            code,
            stderr: output,
            ..
        } = error
        else {
            panic!("expected tool failure");
        };
        assert_eq!(code, 7);
        assert!(output.contains("stdout:\nlink phase context"));
        assert!(output.contains("stderr:\nimplementation failed"));
    }

    /// The U250 shell's DDR reference clock runs at the kernel's 300 MHz and
    /// precedes the kernel clock, with only pulse-width columns in its row.
    /// The clock the hook finds at the compute unit's `ap_clk` decides.
    #[test]
    fn the_hooked_compute_unit_clock_wins_over_a_platform_clock_at_the_target() {
        let report = b"
| Clock Summary
| -------------

Clock                           Waveform(ns)    Period(ns)  Frequency(MHz)
-----                           ------------    ----------  --------------
io_clk_ddr4_01                  {0.000 1.666}   3.333       300.030
  clk_kernel_00_unbuffered_net  {0.000 1.667}   3.333       300.030

| Intra Clock Table
| -----------------

Clock                           WNS(ns)  TNS(ns)  TNS Failing Endpoints  TNS Total Endpoints  \
WHS(ns)  THS(ns)  THS Failing Endpoints  THS Total Endpoints  WPWS(ns)  TPWS(ns)  \
TPWS Failing Endpoints  TPWS Total Endpoints
-----                           -------  -------  ---------------------  -------------------  \
-------  -------  ---------------------  -------------------  --------  --------  \
----------------------  --------------------
io_clk_ddr4_01                                                                                \
                                                                                  2.043     0.000     \
0                       2
  clk_kernel_00_unbuffered_net  0.400    0.000    0                      63854                \
0.009    0.000    0                      63854                1.124     0.000     \
0                       25209

"
        .to_vec();
        let fixture = Fixture::new();
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(fixture.timing_report(), report.clone());
        run_vitis_link(&runner, &fixture.job).expect_err("the DDR clock has no setup columns");

        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(fixture.timing_report(), report);
        runner.attach_download(
            fixture.job.artifacts_dir().join(KERNEL_CLOCK_NAME),
            b"clk_kernel_00_unbuffered_net\n".to_vec(),
        );
        let output = run_vitis_link(&runner, &fixture.job).expect("the hook names the clock");
        let timing = output.timing.expect("timing").kernel;
        assert!((timing.wns_ns - 0.4).abs() < 1e-9);

        let hook = fs_err::read_to_string(fixture.job.artifacts_dir().join(FINAL_TIMING_HOOK_NAME))
            .expect("read hook");
        assert!(hook.contains("NAME =~ */Top}"));
        assert!(hook.contains("REF_PIN_NAME == ap_clk"));
        assert!(hook.contains(KERNEL_CLOCK_NAME));
    }

    #[test]
    fn zero_exit_requires_a_fresh_parseable_timing_report() {
        let fixture = Fixture::new();
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        let error = run_vitis_link(&runner, &fixture.job).expect_err("missing report must fail");
        assert!(error.to_string().contains("did not produce timing report"));

        let fixture = Fixture::new();
        let runner = MockToolRunner::new();
        runner.push_ok("v++", ToolOutput::default());
        runner.attach_download(fixture.timing_report(), b"not a timing report".to_vec());
        run_vitis_link(&runner, &fixture.job).expect_err("unparseable report must fail");
    }

    #[cfg(unix)]
    #[test]
    fn aliased_projects_leave_the_previous_bitstream_intact() {
        for (name, target) in [
            ("vitis.tmp", "artifacts"),
            ("vitis.tmp.package", "artifacts"),
            ("vitis.tmp", "artifacts/missing"),
        ] {
            let mut fixture = Fixture::new();
            fixture.job.mode = VitisLinkMode::Full;
            fixture.job.versal = true;
            let job = &fixture.job;
            let temp = job.work_dir.join(name);
            fs_err::create_dir_all(job.artifacts_dir()).unwrap();
            std::os::unix::fs::symlink(job.work_dir.join(target), &temp).unwrap();
            fs_err::write(&job.output_xclbin, "previous").unwrap();
            let error = fixture.rejected("a project aliases the downloaded files");
            assert!(error.to_string().contains(temp.as_str()));
            assert_eq!(fs_err::read(&job.output_xclbin).unwrap(), b"previous");
        }
    }

    #[test]
    fn post_route_paths_stay_in_the_current_artifacts_directory() {
        let mut redirected = Fixture::new();
        let job = &mut redirected.job;
        job.output_xclbin = job.artifacts_dir().join("../Top.xclbin");
        fs_err::create_dir_all(job.artifacts_dir()).unwrap();
        fs_err::write(&job.output_xclbin, "previous").unwrap();
        let error = redirected.rejected("timing output escapes the downloaded directory");
        assert!(error.to_string().contains("artifacts directory"));
        assert_eq!(
            fs_err::read(&redirected.job.output_xclbin).unwrap(),
            b"previous"
        );
    }
}
