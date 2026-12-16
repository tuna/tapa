//! Packer implementations for `tapa pack`, shared by every target.
//!
//! [`pack_vitis`] projects the top task's external ports into a
//! [`PackageXoInputs`] block and drives `tapa_xilinx::pack_xo` against
//! `<work_dir>/rtl` to produce the `.xo`; a top on the AI Engine packs no
//! PL kernel and gets a `.zip` of the compiled graph ([`pack_aie_zip`]),
//! and the SLASH target packs its own `.zip` ([`pack_slash`]). The runner
//! picks between local and remote dispatch based on `ctx.remote_config`.
//!
//! The `--custom-rtl` overlay applied before Vivado scans `rtl_dir` is
//! [`super::apply_pack_overlays`], shared with the other pack flows.

use camino::Utf8PathBuf;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tapa_ir::{AiePartition, ClockPeriod, Design, FloorplanResult, Graph, WorkState};
use tapa_rtl::module::identifier;
use tapa_rtl::VerilogModule;
// Share the M-AXI suffix vocabulary with the other protocol readers.
use tapa_protocol::{axi_subport_from_suffix, m_axi_suffixes, M_AXI_PREFIX};
use tapa_xilinx::{
    normalize_hls_report_text, pack_ip, pack_xo as xilinx_pack_xo, DeviceInfo, KernelXmlArgs,
    KernelXmlPort, PackageXoInputs, PackagedIp, PortCategory, ToolRunner,
};

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work::FlowSettings;

use super::kernel_xml_ports::{build_kernel_xml_ports, m_axi_param_block, ring_register_ports};
use super::PackArgs;

pub(super) fn pack_vitis(args: &PackArgs, ctx: &CliContext, state: &WorkState) -> Result<()> {
    let (partition, projected) = crate::aie::split(state)?;
    if let (Some(graph), None) = (&partition, &projected) {
        return pack_aie_zip(args, ctx, state, graph);
    }
    // Keep state validation ahead of custom-RTL overlays: malformed persisted
    // state must not mutate the canonical RTL tree before packaging fails.
    resolve_top_task(&state.graph)?;
    let device = resolve_device_settings(&ctx.work_dir, &state.flow)?;
    let target_mhz = tapa_xilinx::tools::vitis::target_frequency_mhz(device.clock_period)?;

    let work = &ctx.work_dir;
    let hdl_dir = work.join("rtl");
    if !hdl_dir.is_dir() {
        return Err(CliError::MissingState {
            name: "RTL directory (run `tapa synth` first, or chain \
                 `tapa analyze synth pack` in one invocation)"
                .to_string(),
            path: hdl_dir,
        });
    }

    super::apply_pack_overlays(&ctx.work_dir, &hdl_dir, &args.custom_rtl)?;

    let package = VitisPackage {
        work_dir: work,
        state,
        design: projected.as_ref().unwrap_or(&state.graph),
        partition: partition.as_ref(),
        target_mhz,
    };
    ctx.with_tool_runner(|runner| package.write(runner, &hdl_dir, &args.output_path("xo"), true))?;
    Ok(())
}

/// A top on the AI Engine packs no PL kernel: a `.zip` of the work state,
/// the graph `tapa synth` compiled, and the argument list `tapa link` adds
/// to the xclbin (see [`crate::aie::PACKAGE_LIBADF`]).
fn pack_aie_zip(
    args: &PackArgs,
    ctx: &CliContext,
    state: &WorkState,
    partition: &tapa_ir::AiePartition,
) -> Result<()> {
    let libadf = crate::aie::dir(&ctx.work_dir, "hw").join("libadf.a");
    if !libadf.is_file() {
        return Err(CliError::MissingState {
            name: "AI Engine graph (run `tapa synth`)".to_string(),
            path: libadf.into(),
        });
    }
    let output = args.output_path("zip");
    let arguments = crate::aie::arguments_json(&state.graph, partition)?;
    super::write_zip(&output, |zip, _| {
        super::add_state_entry(zip, state)?;
        super::add_zip_entry(zip, crate::aie::PACKAGE_LIBADF, &fs_err::read(&libadf)?)?;
        super::add_zip_entry(zip, crate::aie::PACKAGE_ARGUMENTS, arguments.as_bytes())
    })?;
    log::info!("AI Engine graph, with no PL kernel: {}", output.display());
    Ok(())
}

/// Package SLASH directly from the prepared RTL, stopping Vivado after the
/// IP-XACT core is saved rather than manufacturing an intermediate XO.
pub(super) fn pack_slash(args: &PackArgs, ctx: &CliContext, state: WorkState) -> Result<()> {
    validate_slash_top(&state)?;
    let hdl_dir = ctx.work_dir.join("rtl");
    super::apply_pack_overlays(&ctx.work_dir, &hdl_dir, &args.custom_rtl)?;
    let output_path = args.output_path("zip");
    let state = super::stamp_cosim_port_metadata(state);
    ctx.with_tool_runner(|runner| {
        package_prepared_slash_zip(runner, &state, &hdl_dir, &output_path, &ctx.work_dir, None)
    })?;
    Ok(())
}

/// Package an already prepared RTL tree with the K5 SLASH ZIP layout.
///
/// The caller supplies the cosim-stamped state. A candidate also borrows
/// the PL graph and placement it rendered. The synthesis report comes from
/// the original, read-only `report_work_dir`.
pub fn package_prepared_slash_zip(
    runner: &dyn ToolRunner,
    state: &WorkState,
    rtl_dir: &Path,
    zip_path: &Path,
    report_work_dir: &Path,
    candidate: Option<(&Design, &FloorplanResult)>,
) -> Result<Utf8PathBuf> {
    validate_slash_top(state)?;
    if !rtl_dir.is_dir() {
        return Err(CliError::MissingState {
            name: "RTL directory (run `tapa synth` first)".into(),
            path: rtl_dir.to_path_buf(),
        });
    }
    let report_yaml = report_work_dir.join("report.yaml");
    if !report_yaml.is_file() {
        return Err(CliError::MissingState {
            name: "TAPA report (run `tapa synth` first)".into(),
            path: report_yaml,
        });
    }
    super::require_extension(zip_path, "zip", "SLASH package output")?;

    let staging = tempfile::tempdir()?;
    let ip_dir = staging.path().join("impl/ip");
    // A candidate already rendered this exact PL projection.
    let projected;
    let (design, plan) = if let Some((design, plan)) = candidate {
        (design, Some(plan))
    } else {
        projected = crate::aie::split(state)?.1;
        (
            projected.as_ref().unwrap_or(&state.graph),
            state.floorplan.as_ref(),
        )
    };
    let (inputs, _staged_rtl) =
        prepare_package_inputs(&state.flow, design, rtl_dir, &ip_dir, None)?;
    let packaged = pack_ip(runner, &inputs)?;
    write_slash_zip(zip_path, &packaged, &report_yaml, &state.snapshot(plan))?;
    Ok(crate::util::utf8(zip_path))
}

fn validate_slash_top(state: &WorkState) -> Result<()> {
    let top_task = resolve_top_task(&state.graph)?;
    let host_streams: Vec<&str> = top_task
        .ports
        .iter()
        .filter(|port| port.cat.is_stream())
        .map(|port| port.name.as_str())
        .collect();
    if !host_streams.is_empty() {
        return Err(CliError::InvalidArg(format!(
            "the xilinx-slash target does not support host streams at pack time; remove top-level stream port(s) {}",
            host_streams.join(", ")
        )));
    }
    if !top_task
        .ports
        .iter()
        .any(|port| port.cat.is_scalar() || port.cat.is_mmap_like())
    {
        return Err(CliError::InvalidArg(
            "the xilinx-slash target requires the ap_ctrl_hs control protocol; the top task must have a scalar or mmap argument"
                .into(),
        ));
    }
    Ok(())
}

fn prepare_package_inputs(
    flow: &FlowSettings,
    design: &Graph,
    rtl_dir: &Path,
    output_path: &Path,
    report_work_dir: Option<&Path>,
) -> Result<(PackageXoInputs, Option<tempfile::TempDir>)> {
    let top_task = resolve_top_task(design)?;
    let state_root = report_work_dir
        .or_else(|| rtl_dir.parent())
        .unwrap_or(rtl_dir);
    let device = resolve_device_settings(state_root, flow)?;
    let (module, mut kernel_ports) = project_rtl_ports(rtl_dir, design, &top_task.ports)?;
    let rings = design.rings();
    if !rings.is_empty() {
        let slave = format!("{}_control_s_axi", design.top);
        let path = rtl_dir.join(format!("{slave}.v"));
        let source = std::fs::read_to_string(&path)
            .map_err(|e| CliError::Codegen(format!("cannot read `{}`: {e}", path.display())))?;
        kernel_ports.extend(
            ring_register_ports(&rings, &top_task.ports, &kernel_ports, &slave, &source)
                .map_err(|e| CliError::Codegen(format!("`{}`: {e}", path.display())))?,
        );
    }
    if kernel_ports.is_empty() {
        return Err(CliError::InvalidArg(format!(
            "top task `{}` has no external ports; cannot emit kernel.xml",
            design.top
        )));
    }
    let report_paths = report_work_dir
        .map(collect_hls_report_paths)
        .transpose()?
        .unwrap_or_default();
    let staged = stage_master_aliases(rtl_dir, &design.top, module, &mut kernel_ports)?;
    let hdl_dir = staged.as_ref().map_or(rtl_dir, tempfile::TempDir::path);
    let inputs = PackageXoInputs::builder()
        .hdl_dir(crate::util::utf8(hdl_dir))
        .device_info(device)
        .m_axi_params(m_axi_param_block(&kernel_ports))
        .kernel_xml(KernelXmlArgs {
            top_name: design.top.clone(),
            ports: kernel_ports,
        })
        .kernel_out_path(crate::util::utf8(output_path))
        .report_paths(report_paths)
        .build();
    Ok((inputs, staged))
}

/// Resolve the packaged spelling of each direct SLASH memory without
/// losing the logical (possibly indexed) name used by the planner.
pub fn project_master_aliases(
    rtl_dir: &Path,
    design: &Design,
    direct: &mut [KernelXmlPort],
) -> Result<()> {
    let top = resolve_top_task(design)?;
    let (module, mut ports) = project_rtl_ports(rtl_dir, design, &top.ports)?;
    let aliases = assign_master_aliases(&module, &mut ports);
    for port in direct {
        let name = tapa_ir::port::sanitize_array_name(&port.name);
        if let Some(alias) = aliases.get(name.as_str()) {
            port.port.clone_from(alias);
        }
    }
    Ok(())
}

fn assign_master_aliases<'a>(
    module: &VerilogModule,
    ports: &'a mut [KernelXmlPort],
) -> BTreeMap<&'a str, String> {
    // Vivado groups all interfaces without regard to case. Streams keep
    // their declared spelling, even if they come after a matching master.
    let mut first = BTreeMap::new();
    for port in ports
        .iter()
        .filter(|p| matches!(p.category, PortCategory::IStream | PortCategory::OStream))
    {
        if let Some(base) = port.name.to_ascii_lowercase().strip_prefix(M_AXI_PREFIX) {
            first.insert(base.to_owned(), None);
        }
    }
    let mut taken = None;
    let mut aliases = BTreeMap::new();
    for port in ports
        .iter_mut()
        .filter(|p| p.category == PortCategory::MAxi)
    {
        let name = port.name.as_str();
        if *first.entry(name.to_ascii_lowercase()).or_insert(Some(name)) == Some(name) {
            continue;
        }
        // Reserve even later masters and any matching internal wires.
        // Repeated references to one shared bus keep the same spelling.
        let used: &mut BTreeSet<_> = taken.get_or_insert_with(|| {
            module
                .declared_names()
                .filter_map(|s| {
                    s.rsplit_once('_')
                        .map(|(base, _)| base.to_ascii_lowercase())
                })
                .collect()
        });
        let alias = aliases.entry(name).or_insert_with(|| {
            let mut alias = format!("{name}_tapa");
            while !used.insert(format!("{M_AXI_PREFIX}{alias}").to_ascii_lowercase()) {
                alias.push_str("_tapa");
            }
            alias
        });
        port.port.clone_from(alias);
    }
    aliases
}

// Vivado folds the case of physical master names during IP inference.
// Give each distinct memory its own master in the packaging copy only.
// Kernel argument names, IDs, register addresses and source RTL stay put.
fn stage_master_aliases(
    rtl_dir: &Path,
    top: &str,
    mut module: VerilogModule,
    ports: &mut [KernelXmlPort],
) -> Result<Option<tempfile::TempDir>> {
    use tapa_rtl::{
        builder::Expr,
        mutation::MutableModule,
        port::Direction,
        signal::{Signal, SignalKind},
    };
    let aliases = assign_master_aliases(&module, ports);
    if aliases.is_empty() {
        return Ok(None);
    }
    let existing: BTreeSet<_> = module.signals.iter().map(|s| identifier(&s.name)).collect();
    let mut wires = Vec::new();
    let mut drivers = Vec::new();
    for pin in &mut module.ports {
        let Some((base, suffix)) = master_pin(&pin.name) else {
            continue;
        };
        let Some(alias) = aliases.get(base) else {
            continue;
        };
        let physical = format!("{M_AXI_PREFIX}{alias}{suffix}");
        let logical = std::mem::replace(&mut pin.name, physical.clone());
        if !existing.contains(identifier(&logical)) {
            wires.push(Signal::new(&logical, SignalKind::Wire, pin.width.clone()));
        }
        drivers.push(match pin.direction {
            Direction::Input => (logical, physical),
            Direction::Output => (physical, logical),
            Direction::Inout => {
                return Err(CliError::Codegen(format!(
                    "bidirectional M-AXI pin `{logical}` has no master direction"
                )))
            }
        });
    }
    module.signals.extend(wires);
    let mut module = MutableModule::from_parsed(module);
    for (dst, src) in drivers {
        module.drive(dst, Expr::ident(src));
    }
    let rtl = module
        .emit()
        .map_err(|e| CliError::Codegen(e.to_string()))?;
    let staged = tempfile::tempdir()?;
    tapa_xilinx::copy_tree(
        &crate::util::utf8(rtl_dir),
        &crate::util::utf8(staged.path()),
    )?;
    crate::state::json::write_bytes_atomic(staged.path(), format!("{top}.v"), rtl.as_bytes())?;
    Ok(Some(staged))
}

fn write_slash_zip(
    output_path: &Path,
    packaged: &PackagedIp,
    report: &Path,
    state: &impl serde::Serialize,
) -> Result<()> {
    super::write_zip(output_path, |zip, destination| {
        super::add_dir_to_zip(zip, packaged.path.as_std_path(), "impl/ip", destination)?;
        super::add_zip_entry(zip, "hls_data.json", packaged.hls_data.as_bytes())?;
        super::add_zip_entry(zip, "kernel.xml", packaged.kernel_xml.as_bytes())?;
        super::add_synthesis_report(zip, report)?;
        super::add_state_entry(zip, state)
    })
}

fn resolve_top_task(design: &Design) -> Result<&tapa_ir::Task> {
    design.tasks.get(&design.top).ok_or_else(|| {
        CliError::Codegen(format!(
            "tapa.json does not contain the top task `{}`",
            design.top
        ))
    })
}

fn resolve_device_settings(work_dir: &Path, flow: &FlowSettings) -> Result<DeviceInfo> {
    let state_path = crate::state::work::path_in(work_dir);
    let missing = |field: &str| CliError::MissingState {
        name: format!("`{field}` (run `synth` first to populate it)"),
        path: state_path.clone(),
    };
    let part_num = flow.part_num.clone().ok_or_else(|| missing("part_num"))?;
    let clock_period = flow.clock_period.ok_or_else(|| missing("clock_period"))?;
    // The type rules out everything but zero, which no device can run at.
    if clock_period == ClockPeriod::ZERO {
        return Err(CliError::InvalidArg(
            "synthesized target clock period is zero; rerun `tapa synth`".to_string(),
        ));
    }
    Ok(DeviceInfo {
        part_num,
        clock_period,
    })
}

fn project_rtl_ports(
    rtl_dir: &Path,
    design: &Design,
    ports: &[tapa_ir::Port],
) -> Result<(VerilogModule, Vec<KernelXmlPort>)> {
    let rtl_path = rtl_dir.join(format!("{}.v", design.top));
    let source = std::fs::read_to_string(&rtl_path).map_err(|e| {
        CliError::Codegen(format!(
            "cannot read top RTL `{}` for kernel.xml port projection: {e}",
            rtl_path.display(),
        ))
    })?;
    let module = VerilogModule::parse_top(&source, &design.top).map_err(|e| {
        CliError::Codegen(format!(
            "cannot parse top RTL `{}` for kernel.xml port projection: {e}",
            rtl_path.display(),
        ))
    })?;
    let streams = ports
        .iter()
        .filter(|p| p.ring.is_none() && p.cat.is_stream())
        .flat_map(|p| p.kernel_arg_names(design.target));
    let bases = master_widths(&module, &rtl_path, streams)?;
    let ports = build_kernel_xml_ports(design.target, ports, &bases);
    Ok((module, ports))
}

fn master_pin(name: &str) -> Option<(&str, &'static str)> {
    let rest = identifier(name).strip_prefix(M_AXI_PREFIX)?;
    m_axi_suffixes().find_map(|suffix| Some((rest.strip_suffix(suffix)?, suffix)))
}

/// The M-AXI ports the top RTL declares, by base name, each with the width
/// of its data bus when the RTL states one. HLS can round elements up to a
/// power of two bytes, so the element width can differ from the bus width.
fn master_widths<'a>(
    module: &'a VerilogModule,
    rtl_path: &Path,
    streams: impl IntoIterator<Item = String>,
) -> Result<BTreeMap<&'a str, Option<u32>>> {
    // AXIS names can also start with m_axi_. Consult declarations only
    // when such a pin could be mistaken for an unknown master suffix.
    let streams = std::cell::LazyCell::new(|| streams.into_iter().collect::<BTreeSet<_>>());
    let mut out = BTreeMap::new();
    for port in &module.ports {
        let Some((base, suffix)) = master_pin(&port.name) else {
            // Keep the existing drift diagnostic scoped to ordinary identifiers.
            if !port.name.starts_with(M_AXI_PREFIX) {
                continue;
            }
            if let Some((bus, "TDATA" | "TVALID" | "TREADY" | "TKEEP" | "TLAST")) =
                port.name.rsplit_once('_')
            {
                if streams.contains(bus) {
                    continue;
                }
            }
            return Err(CliError::Codegen(format!(
                "top RTL `{}` has M-AXI port `{}`, whose suffix is not in \
                 tapa_protocol::m_axi_suffixes; add it there so every \
                 reader of the vocabulary agrees",
                rtl_path.display(),
                port.name,
            )));
        };
        let width = out.entry(base).or_insert(None);
        if axi_subport_from_suffix(suffix) != "DATA" {
            continue;
        }
        tapa_codegen::m_axi::merge_data_width(width, module, port).map_err(|conflict| {
            CliError::Codegen(format!(
                "top RTL `{}` has conflicting data widths on `{M_AXI_PREFIX}{base}`: {conflict}",
                rtl_path.display()
            ))
        })?;
    }
    Ok(out)
}

/// Collect HLS reports for the `.xo` under `report/`: the work-dir-level
/// `report.{json,yaml}` at the archive root, plus each task's `.xml` (the
/// primary schema downstream tooling reads) and `.rpt` files. The `.xml` /
/// `.rpt` sources are staged under `<work_dir>/pack_reports/` with work-dir
/// paths scrubbed by [`hls_report_sanitizer`] before they are bundled;
/// [`super::collect_hls_reports`] owns the walk and the per-task
/// `report/<task>/` archive layout.
fn collect_hls_report_paths(work_dir: &Path) -> Result<Vec<(Utf8PathBuf, String)>> {
    let staged_root = work_dir.join("pack_reports");
    if staged_root.exists() {
        fs_err::remove_dir_all(&staged_root)?;
    }
    let mut reports = Vec::<(Utf8PathBuf, String)>::new();
    let state_path = work_dir.join(crate::state::work::FILE_NAME);
    if !state_path.is_file() {
        return Err(CliError::MissingState {
            name: "typed flow state for the link package".into(),
            path: state_path,
        });
    }
    reports.push((
        crate::util::utf8(&state_path),
        crate::state::work::FILE_NAME.to_owned(),
    ));
    for file in ["report.json", "report.yaml"] {
        let path = work_dir.join(file);
        if path.is_file() {
            reports.push((crate::util::utf8(path), file.to_owned()));
        }
    }
    let sanitize = hls_report_sanitizer(work_dir)?;
    for (source, arcname) in super::collect_hls_reports(work_dir, |path| {
        matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("xml" | "rpt")
        )
    })? {
        let task_rel = arcname
            .strip_prefix("report/")
            .expect("collect_hls_reports names are report/-prefixed");
        let staged_path = staged_root.join(task_rel);
        if let Some(parent) = staged_path.parent() {
            fs_err::create_dir_all(parent)?;
        }
        let text = fs_err::read_to_string(&source)?;
        fs_err::write(&staged_path, sanitize(&text))?;
        reports.push((crate::util::utf8(staged_path), arcname));
    }
    reports.sort();
    Ok(reports)
}

/// Collapse absolute and parent-relative source paths to `rewritten/…`.
/// The whole package uses the same roots, including any symlink spelling.
fn hls_report_sanitizer(work_dir: &Path) -> Result<impl Fn(&str) -> String> {
    let canonical = fs_err::canonicalize(work_dir).ok();
    let mut roots = Vec::new();
    for path in canonical.as_deref().into_iter().chain([work_dir]) {
        let path = path.to_string_lossy().replace('\\', "/");
        if path.starts_with('/') {
            roots.push(regex::escape(&path));
        }
        let relative = regex::escape(path.strip_prefix('/').unwrap_or(&path));
        roots.push(format!(r"(?:\.\./)+{relative}"));
    }
    let paths = regex::Regex::new(&format!("(?:{})/rewritten/", roots.join("|")))
        .map_err(|error| CliError::Archive(format!("cannot match report source paths: {error}")))?;
    Ok(move |text: &str| {
        let text = normalize_hls_report_text(text);
        canonicalize_report_tables(&paths.replace_all(&text, "rewritten/"))
    })
}

fn canonicalize_report_tables(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let row = line.trim();
        if row.starts_with('+') && row.chars().all(|c| c == '+' || c == '-') {
            let cols = row.matches('+').count().saturating_sub(1).max(1);
            for _ in 0..cols {
                out.push_str("+---");
            }
            out.push('+');
        } else if row.starts_with('|') && row.ends_with('|') {
            for cell in row.trim_matches('|').split('|') {
                out.push_str("| ");
                out.push_str(cell.trim());
                out.push(' ');
            }
            out.push('|');
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.pop();
    }
    out
}

/// A Vitis package uses the PL projection for its XO and the original
/// graph for the AI Engine sidecars. Each candidate has its own output
/// paths and omits the regular pack's synthesis reports.
pub struct VitisPackage<'a> {
    pub work_dir: &'a Path,
    pub state: &'a WorkState,
    pub design: &'a Graph,
    pub partition: Option<&'a AiePartition>,
    pub target_mhz: u32,
}

impl VitisPackage<'_> {
    pub fn write(
        self,
        runner: &dyn ToolRunner,
        rtl_dir: &Path,
        xo_path: &Path,
        reports: bool,
    ) -> Result<Utf8PathBuf> {
        use tapa_xilinx::tools::aie::pl_control;
        let (inputs, _staged_rtl) = prepare_package_inputs(
            &self.state.flow,
            self.design,
            rtl_dir,
            xo_path,
            reports.then_some(self.work_dir),
        )?;
        let xo = xilinx_pack_xo(runner, &inputs)?;
        let Some((output, run_forever)) = self.stage_aie_graph(xo.as_std_path())? else {
            return Ok(xo);
        };
        let platform = self.state.flow.platform.as_deref().unwrap_or_default();
        let graph_dir = crate::aie::dir(self.work_dir, "hw");
        let tiles = pl_control::control_tiles(&graph_dir)?;
        let reset = if run_forever {
            pl_control::reset_steps(&graph_dir, &tiles)?
        } else {
            Vec::new()
        };
        // A failed v++ may leave a partial file. Keep it out of the paths
        // that link discovers, including when repacking an existing design.
        let staging = tempfile::tempdir_in(output.parent().unwrap_or_else(|| Path::new(".")))?;
        let job = pl_control::AiePlControlJob::builder()
            .platform(platform.to_string())
            .target_mhz(self.target_mhz)
            .work_dir(crate::aie::dir(self.work_dir, "pl-control"))
            .output(crate::util::utf8(staging.path().join("controller.xo")))
            .tiles(tiles)
            .reset(reset)
            .build();
        pl_control::compile(runner, &job)?;
        let metadata = fs_err::metadata(&job.output)?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(CliError::Codegen(
                "v++ did not produce an AI Engine PL controller".into(),
            ));
        }
        fs_err::rename(&job.output, &output)?;
        log::info!("AI Engine PL control: {}", output.display());
        Ok(xo)
    }

    /// Publish the AI Engine graph and connectivity beside the XO. A graph
    /// with PL control also needs a controller built for its restart policy.
    fn stage_aie_graph(&self, xo: &Path) -> Result<Option<(PathBuf, bool)>> {
        let [libadf_out, cfg_out, controller] = tapa_xilinx::tools::vitis::reset_aie_sidecars(xo)?;
        let Some(partition) = self.partition else {
            return Ok(None);
        };
        let libadf = crate::aie::dir(self.work_dir, "hw").join("libadf.a");
        if !libadf.is_file() {
            if self.state.flow.skip_aie {
                log::warn!(
                    "no AI Engine graph to package (synthesized with `--skip-aie`): the .xo serves \
                     hybrid cosimulation only"
                );
                return Ok(None);
            }
            return Err(CliError::MissingState {
                name: "AI Engine graph (run `tapa synth` without `--skip-aie`)".to_string(),
                path: libadf.into(),
            });
        }
        let platform = self.state.flow.platform.as_deref().unwrap_or_default();
        let control = tapa_xilinx::tools::aie::pl_control::required(platform);
        fs_err::copy(&libadf, &libadf_out)?;
        fs_err::write(
            &cfg_out,
            crate::aie::link_config(&self.state.graph.top, partition, control),
        )?;
        log::info!(
            "AI Engine graph: {} and {}",
            libadf_out.display(),
            cfg_out.display()
        );
        Ok(control.then_some((controller, partition.run_forever)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{state_with_top, top_task};
    use std::io::{Read as _, Write as _};
    use tapa_ir::{Target, TaskLevel};
    use tapa_xilinx::{MockToolRunner, ToolOutput};

    fn pl_only_state() -> WorkState {
        let mut state = state_with_top(Target::XilinxVitis, top_task(TaskLevel::Upper));
        state.flow.synthed = true;
        state
    }

    fn packaging_state() -> WorkState {
        let mut state = crate::testutil::scalar_top();
        state.flow.synthed = true;
        state.flow.part_num = Some("xcvu37p-fsvh2892-2L-e".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state
    }

    fn write_prepared_rtl(root: &Path) -> std::path::PathBuf {
        let rtl_dir = root.join("rtl");
        fs_err::create_dir_all(&rtl_dir).expect("create RTL directory");
        fs_err::write(
            rtl_dir.join("Top.v"),
            "module Top(input wire ap_clk, input wire [31:0] n); endmodule\n",
        )
        .expect("write top RTL");
        rtl_dir
    }

    fn mock_xo_bytes(root: &Path, name: &str) -> Vec<u8> {
        let path = root.join(name);
        let file = fs_err::File::create(&path).expect("create mock XO");
        let mut archive = zip::ZipWriter::new(file);
        let options: zip::write::FileOptions<'_, '_, ()> = zip::write::FileOptions::default();
        archive
            .start_file("ip/stub.txt", options)
            .expect("start mock XO entry");
        archive.write_all(b"stub").expect("write mock XO entry");
        archive.finish().expect("finish mock XO");
        fs_err::read(path).expect("read mock XO")
    }

    fn xo_entry(path: &Path, name: &str) -> Option<Vec<u8>> {
        let bytes = fs_err::read(path).expect("read XO");
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("open XO");
        let mut entry = archive.by_name(name).ok()?;
        let mut out = Vec::new();
        entry.read_to_end(&mut out).expect("read XO entry");
        Some(out)
    }

    fn mock_pack_runner(root: &Path, seed: &str) -> MockToolRunner {
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(mock_xo_bytes(root, seed));
        runner
    }

    fn aie_state(skip_aie: bool) -> WorkState {
        let mut state = crate::testutil::state_from_json(
            r#"{
                "schema_version": 4,
                "cflags": [], "top": "Top", "target": "xilinx-vitis",
                "tasks": {
                    "Top": {"readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "upper",
                        "synth": "hls", "ports": [{"cat": "scalar", "name": "n", "type": "int", "width": 32}],
                        "tasks": {"Add": [{"args": {"n": {"arg": "n", "cat": "scalar"}}}]}, "fifos": {}},
                    "Add": {"readable_name": "Add", "srcs": ["Add.cpp"], "include_dirs": [], "defines": [], "level": "lower",
                        "synth": "aie", "ports": [{"cat": "scalar", "name": "n", "type": "int", "width": 32}],
                        "tasks": {}, "fifos": {}}
                }
            }"#,
        );
        state.flow.skip_aie = skip_aie;
        state
    }

    fn package<'a>(
        work_dir: &'a Path,
        state: &'a WorkState,
        partition: Option<&'a AiePartition>,
    ) -> VitisPackage<'a> {
        VitisPackage {
            work_dir,
            state,
            design: &state.graph,
            partition,
            target_mhz: 300,
        }
    }

    fn write_sidecars(
        work: &Path,
        state: &WorkState,
        xo: &Path,
    ) -> Result<Option<(PathBuf, bool)>> {
        package(work, state, crate::aie::partition(state)?.as_ref()).stage_aie_graph(xo)
    }

    #[test]
    fn aie_sidecars_require_a_current_graph_and_remove_stale_outputs() {
        for (state, missing) in [
            (pl_only_state(), false),
            (aie_state(true), false),
            (aie_state(false), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let xo = dir.path().join("..xo");
            let paths = ["libadf.a", "aie.cfg", "aie_control.xo", "aie_control.so"]
                .map(|suffix| dir.path().join(format!("..{suffix}")));
            for path in &paths {
                fs_err::write(path, "stale").unwrap();
            }
            let result = write_sidecars(dir.path(), &state, &xo);
            if missing {
                assert!(matches!(result, Err(CliError::MissingState { .. })));
            } else {
                assert!(result.unwrap().is_none());
            }
            assert!(paths.iter().all(|p| !p.exists()));
        }
    }

    fn current_aie_graph() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let graph_dir = dir.path().join("aie").join("hw");
        fs_err::create_dir_all(&graph_dir).unwrap();
        fs_err::write(graph_dir.join("libadf.a"), "current graph").unwrap();
        let xo = dir.path().join("k.v1.xo");
        (dir, xo)
    }

    #[test]
    fn aie_sidecars_copy_the_current_graph() {
        let (dir, xo) = current_aie_graph();
        let state = aie_state(false);
        let cfg = xo.with_extension("aie.cfg");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("missing"), &cfg).unwrap();
        assert!(write_sidecars(dir.path(), &state, &xo).unwrap().is_none());
        assert!(!dir.path().join("missing").exists());
        assert_eq!(
            fs_err::read_to_string(xo.with_extension("libadf.a")).unwrap(),
            "current graph"
        );
        assert_eq!(fs_err::read_to_string(&cfg).unwrap(), "[connectivity]\n");
    }

    #[test]
    fn vck5000_sidecars_include_pl_control_connectivity() {
        let (dir, xo) = current_aie_graph();
        let mut state = aie_state(false);
        state.flow.platform = Some("xilinx_vck5000_gen4x8_qdma_2_202220_1".into());
        let cfg = xo.with_extension("aie.cfg");
        let control = xo.with_extension("aie_control.xo");
        fs_err::write(&control, "stale").unwrap();
        let (output, _) = write_sidecars(dir.path(), &state, &xo)
            .unwrap()
            .expect("PL control");
        assert_eq!(output, control);
        assert!(!control.exists());
        assert_eq!(
            fs_err::read_to_string(cfg).expect("read connectivity"),
            "[connectivity]\n\
             nk=tapa_aie_pl_control:1:controller_1\n\
             stream_connect=controller_1.output:ai_engine_0.tapa_ctrl\n\
             stream_connect=ai_engine_0.tapa_ctrl_ret:controller_1.response\n"
        );
    }

    /// A base whose only surviving port carries the optional REGION
    /// attribute must still be recognized through the shared vocabulary.
    #[test]
    fn case_distinct_masters_keep_argument_names_and_pin_directions() {
        use crate::testutil::port;
        use tapa_ir::ArgCategory::{Istream, Mmap};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Top.v");
        let rtl = r"module Helper(input [127:0] m_axi_A_RDATA); endmodule
                      (* keep_hierarchy = 1 *) module Top(input [3:0] m_axi_a_ARREGION,
                      input [31:0] m_axi_A_RDATA, output [3:0] m_axi_A_AWREGION,
                      output m_axi_A_tapa_ARVALID, input [63:0] \m_axi_b_RDATA ,
                      input [31:0] m_axi_b_TDATA);
                      assign m_axi_A_AWREGION = m_axi_A_RDATA[3:0]; endmodule";
        fs_err::write(&path, rtl).unwrap();
        let mut state = crate::testutil::scalar_top();
        state.graph.target = tapa_ir::Target::XilinxVitis;
        let args = [
            port("a", Mmap, "int*", 32),
            port("A", Mmap, "int*", 32),
            port("A_tapa", Mmap, "int*", 32),
            port("b", Mmap, "int*", 32),
            port("m_axi_b", Istream, "int", 32),
        ];
        let (module, mut ports) = project_rtl_ports(dir.path(), &state.graph, &args).unwrap();
        let bases = master_widths(&module, &path, ["m_axi_b".into()]).unwrap();
        assert_eq!(
            bases.into_keys().collect::<Vec<_>>(),
            ["A", "A_tapa", "a", "b"]
        );
        let staged = stage_master_aliases(dir.path(), "Top", module, &mut ports)
            .unwrap()
            .unwrap();
        assert_eq!(ports[3].port, "b_tapa");
        assert_eq!(ports[3].width, 64);
        assert_eq!(ports[4].name, "m_axi_b");
        assert_eq!(ports[1].name, "A");
        assert_eq!(ports[1].port, "A_tapa_tapa");
        assert_eq!(fs_err::read_to_string(path).unwrap(), rtl);
        let src = fs_err::read_to_string(staged.path().join("Top.v")).unwrap();
        assert!(src.starts_with(rtl.split_once("Top(").unwrap().0));
        assert!(src.contains("input wire [31:0] m_axi_b_TDATA"));
        assert!(src.contains(r"assign \m_axi_b_RDATA  = m_axi_b_tapa_RDATA;"));
        assert!(src.contains("assign m_axi_A_RDATA = m_axi_A_tapa_tapa_RDATA;"));
        assert!(src.contains("assign m_axi_A_tapa_tapa_AWREGION = m_axi_A_AWREGION;"));
        assert!(src.contains("assign m_axi_A_AWREGION = m_axi_A_RDATA[3:0];"));
    }

    #[test]
    fn m_axi_projection_uses_one_known_width_across_data_channels() {
        let path = Path::new("Top.v");
        let source = "module Top #(parameter BUS = 128) (\
            input [BUS-1:0] m_axi_a_RDATA, output [2*64-1:0] m_axi_a_WDATA, \
            input [2*64-1:0] m_axi_b_RDATA, output [127:0] m_axi_b_WDATA, \
            input [2*64-1:0] m_axi_c_RDATA); endmodule";
        let module = VerilogModule::parse(source).unwrap();
        let bases = master_widths(&module, path, []).unwrap();
        assert_eq!(bases["a"], Some(128));
        assert_eq!(bases["b"], Some(128));
        assert_eq!(bases["c"], None);

        let bad =
            VerilogModule::parse(&source.replace("2*64-1:0] m_axi_a", "63:0] m_axi_a")).unwrap();
        let error = master_widths(&bad, path, []).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("conflicting data widths on `m_axi_a`"),
            "{error}"
        );
    }

    /// An M-AXI port the shared vocabulary does not know is a drift signal,
    /// not something to skip: kernel.xml would describe fewer interfaces
    /// than the RTL actually has.
    #[test]
    fn an_unknown_m_axi_suffix_fails_the_projection() {
        for pin in ["m_axi_a_ARFUTURE", "m_axi_undeclared_TDATA"] {
            let module = VerilogModule::parse(&format!(
                "module Top(input m_axi_a_ARVALID, input {pin}); endmodule"
            ))
            .unwrap();
            let err = master_widths(&module, Path::new("Top.v"), ["m_axi_a".into()]).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(pin) && msg.contains("m_axi_suffixes"), "{msg}");
        }
    }

    #[test]
    fn candidate_packaging_uses_explicit_paths_and_omits_reports() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = write_prepared_rtl(dir.path());
        fs_err::write(dir.path().join("report.yaml"), "candidate: report\n").expect("write report");
        let xo_path = dir.path().join("artifacts/candidate.xo");
        let runner = mock_pack_runner(dir.path(), "candidate-seed.xo");

        let state = packaging_state();
        let output = package(dir.path(), &state, None)
            .write(&runner, &rtl_dir, &xo_path, false)
            .expect("package candidate");

        assert_eq!(output.as_std_path(), xo_path);
        assert!(xo_entry(&xo_path, "report.yaml").is_none());
        assert!(!dir.path().join("pack_reports").exists());
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0]
            .local_args()
            .iter()
            .any(|arg| arg == rtl_dir.to_str().unwrap()));
        let download = &calls[0].downloads[0];
        assert_eq!(download.as_std_path().file_name(), xo_path.file_name());
        assert_eq!(
            download.as_std_path().parent().unwrap().parent(),
            xo_path.parent()
        );
        assert!(calls[0]
            .local_args()
            .iter()
            .any(|arg| arg == download.as_str()));
    }

    #[test]
    fn normal_packaging_bundles_reports_when_requested() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = write_prepared_rtl(dir.path());
        fs_err::write(dir.path().join("report.yaml"), "normal: report\n").expect("write report");
        let state = packaging_state();
        crate::state::work::store(dir.path(), &state).unwrap();
        let xo_path = dir.path().join("normal.xo");
        let runner = mock_pack_runner(dir.path(), "normal-seed.xo");
        let old_graph = xo_path.with_extension("libadf.a");
        fs_err::write(&old_graph, "old graph").unwrap();
        package(dir.path(), &state, None)
            .write(&runner, &rtl_dir, &xo_path, true)
            .expect("package normal output");
        assert!(!old_graph.exists());

        assert_eq!(
            xo_entry(&xo_path, "report.yaml"),
            Some(b"normal: report\n".to_vec()),
        );
        assert!(xo_entry(&xo_path, crate::state::work::FILE_NAME).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn sidecars_follow_the_published_xo_when_the_output_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let requested = work.join(std::ffi::OsStr::from_bytes(b"k\xff.xo"));
        let published = crate::util::utf8(&requested);
        let unrelated = requested.with_extension("libadf.a");
        let old_graph = published.with_extension("libadf.a");
        fs_err::write(&unrelated, "keep").unwrap();
        fs_err::write(&old_graph, "old graph").unwrap();

        let state = packaging_state();
        crate::state::work::store(work, &state).unwrap();
        let runner = mock_pack_runner(work, "seed.xo");
        let xo = package(work, &state, None)
            .write(&runner, &write_prepared_rtl(work), &requested, true)
            .unwrap();
        assert_eq!(xo, published);
        assert!(xo.is_file() && !old_graph.exists());
        assert_eq!(fs_err::read(&unrelated).unwrap(), b"keep");
    }

    #[test]
    fn invalid_state_is_rejected_before_custom_rtl_overlay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = write_prepared_rtl(dir.path());
        let top_rtl = rtl_dir.join("Top.v");
        let original = fs_err::read(&top_rtl).expect("read original RTL");
        let replacement = dir.path().join("replacement.v");
        fs_err::write(&replacement, "module Top; endmodule\n").expect("write replacement");
        let mut state = packaging_state();
        state.graph.tasks.remove("Top");
        let args = PackArgs {
            output: None,
            custom_rtl: vec![replacement],
        };
        let ctx = crate::testutil::ctx_at(dir.path());

        let error = pack_vitis(&args, &ctx, &state)
            .expect_err("invalid state must fail before applying an RTL overlay");

        assert!(matches!(error, CliError::Codegen(_)));
        assert_eq!(
            fs_err::read(top_rtl).expect("read RTL after failure"),
            original
        );
    }

    /// Negative, infinite, and non-numeric periods cannot reach here — the
    /// state file will not deserialize into a [`ClockPeriod`]. Zero is the
    /// one invalid value the type still admits.
    #[test]
    fn packaging_rejects_a_zero_persisted_clock_period() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flow = FlowSettings {
            part_num: Some("xcvu37p-fsvh2892-2L-e".to_string()),
            clock_period: Some(ClockPeriod::ZERO),
            ..FlowSettings::default()
        };
        let error =
            resolve_device_settings(dir.path(), &flow).expect_err("a zero period must fail");
        assert!(
            matches!(error, CliError::InvalidArg(ref message)
                if message.contains("clock period") && message.contains("tapa synth")),
            "got {error}",
        );
    }

    #[test]
    fn sanitize_hls_report_text_removes_work_dir_paths() {
        let work_dir =
            Path::new("/home/tapa/execroot/_main/bazel-out/bin/tests/apps/vadd/vadd-xo[0].tapa");
        let text = "\
SOURCE=\"/home/tapa/execroot/_main/bazel-out/bin/tests/apps/vadd/vadd-xo[0].tapa/rewritten/Add.cpp:39\"\n\
| ../../home/tapa/execroot/_main/bazel-out/bin/tests/apps/vadd/vadd-xo[0].tapa/rewritten/Add.cpp:17 in add |\n";

        let sanitize = hls_report_sanitizer(work_dir).unwrap();
        let sanitized = sanitize(text);
        assert_eq!(
            sanitize(&text.replace("../../", &"../".repeat(32))),
            sanitized
        );
        assert!(!sanitized.contains("vadd-xo[0].tapa"));
        assert!(sanitized.contains("SOURCE=\"rewritten/Add.cpp:39\""));
        assert!(sanitized.contains("| rewritten/Add.cpp:17 in add |"));
    }

    #[test]
    fn sanitize_hls_report_text_removes_tool_runfiles_and_table_padding() {
        let work_dir = Path::new("/work/vadd-xo.tapa");
        let text = "\
+--------------+------------------------------------------------------------------------------------------------------------------------------------+\n\
| Location     | Access Location                                                                                                                    |\n\
+--------------+------------------------------------------------------------------------------------------------------------------------------------+\n\
| rewritten/Add.cpp  | /home/tapa/.cache/bazel/x/sandbox/processwrapper-sandbox/8697/execroot/_main/bazel-out/k8-opt-exec/bin/tapa/tapa.runfiles/_main/tapa-lib/tapa/xilinx/hls/stream.h:150:11     |\n\
+--------------+------------------------------------------------------------------------------------------------------------------------------------+\n";

        let sanitized = hls_report_sanitizer(work_dir).unwrap()(text);
        assert!(!sanitized.contains("processwrapper-sandbox"));
        assert!(sanitized.contains("tapa-lib/tapa/xilinx/hls/stream.h:150:11"));
        assert!(sanitized.contains("+---+---+"));
        assert!(sanitized.contains("| Location | Access Location |"));
    }

    #[test]
    fn sanitize_hls_report_text_normalizes_xml_row_ids() {
        let work_dir = Path::new("/work/vadd-xo.tapa");
        let text = r#"<row id="2" col0="operator&gt;&gt;">
  <row id="1" col0="read"/>
</row>
"#;

        let sanitized = hls_report_sanitizer(work_dir).unwrap()(text);
        assert!(!sanitized.contains(r#"row id="1""#));
        assert!(!sanitized.contains(r#"row id="2""#));
        assert_eq!(sanitized.matches(r#"row id="0""#).count(), 2);
    }

    #[test]
    fn slash_zip_has_the_link_and_cosim_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ip_dir = dir.path().join("unpacked/impl/ip");
        fs_err::create_dir_all(ip_dir.join("hdl")).expect("hdl");
        fs_err::create_dir_all(ip_dir.join("xgui")).expect("xgui");
        fs_err::write(ip_dir.join("component.xml"), "<component/>").expect("component");
        fs_err::write(ip_dir.join("hdl/Top.v"), "module Top; endmodule").expect("RTL");
        fs_err::write(ip_dir.join("xgui/Top.tcl"), "# xgui").expect("xgui");
        let report = dir.path().join("report.yaml");
        fs_err::write(&report, "clock: 3.33\n").expect("report");
        let mut state = packaging_state();
        state.graph.target = tapa_ir::Target::XilinxSlash;
        let top = state.graph.tasks.get_mut("Top").expect("top");
        top.ports[0].cat = tapa_ir::ArgCategory::Mmap;
        top.ports[0].ctype = "int*".into();
        let output = dir.path().join("vadd.zip");

        let package = PackagedIp {
            path: crate::util::utf8(&ip_dir),
            hls_data: "{\"Args\":{}}\n".into(),
            kernel_xml: "<root/>\n".into(),
        };
        let stamped = super::super::stamp_cosim_port_metadata(state);
        let pack = || write_slash_zip(&output, &package, &report, &stamped);
        pack().expect("write SLASH zip");
        let previous = fs_err::read(&output).unwrap();
        fs_err::remove_file(&report).unwrap();
        pack().expect_err("the required synthesis report is missing");
        assert_eq!(fs_err::read(&output).unwrap(), previous);
        fs_err::write(&report, "clock: 4.0\n").unwrap();
        pack().expect("retry after repairing the report");
        assert_ne!(fs_err::read(&output).unwrap(), previous);

        let mut archive =
            zip::ZipArchive::new(fs_err::File::open(output).expect("open zip")).expect("parse zip");
        let names: Vec<String> = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .expect("entry")
                    .name()
                    .expect("name")
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            [
                "impl/ip/component.xml",
                "impl/ip/hdl/Top.v",
                "impl/ip/xgui/Top.tcl",
                "hls_data.json",
                "kernel.xml",
                "report.yaml",
                "tapa.json",
            ]
        );
        let mut packed_state = String::new();
        archive
            .by_name("tapa.json")
            .expect("state entry")
            .read_to_string(&mut packed_state)
            .expect("read state");
        let packed_state = WorkState::from_json(&packed_state).expect("parse packed state");
        assert_eq!(packed_state.graph.target, tapa_ir::Target::XilinxSlash);
        assert_eq!(
            packed_state.graph.tasks["Top"].ports[0].mmap_addr_width,
            Some(64),
            "the state entry carries the cosim mmap metadata"
        );
    }

    #[test]
    fn slash_pack_rejects_host_streams_and_non_handshake_tops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = PackArgs {
            output: None,
            custom_rtl: vec![],
        };
        let ctx = crate::testutil::ctx_at(dir.path());
        let mut state = packaging_state();
        state.graph.target = tapa_ir::Target::XilinxSlash;
        let mut stream = state.graph.tasks["Top"].ports[0].clone();
        stream.name = "input".into();
        stream.cat = tapa_ir::ArgCategory::Istream;
        state.graph.tasks.get_mut("Top").unwrap().ports.push(stream);
        let error = pack_slash(&args, &ctx, state.clone()).expect_err("host stream must fail");
        assert!(error.to_string().contains("host streams"), "{error}");
        assert!(error.to_string().contains("input"), "{error}");

        state.graph.tasks.get_mut("Top").unwrap().ports.clear();
        let error = pack_slash(&args, &ctx, state).expect_err("ap_ctrl_none must fail");
        assert!(error.to_string().contains("ap_ctrl_hs"), "{error}");
    }
}
