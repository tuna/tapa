//! Vivado packaging for standalone and floorplanned PL kernels.
//! A top on the AI Engine has no PL kernel and archives its graph directly.

use camino::Utf8PathBuf;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use tapa_ir::vbin::ShellType;
use tapa_ir::{AiePartition, ClockPeriod, Design, FloorplanResult, Graph, Target, WorkState};
use tapa_rtl::module::identifier;
use tapa_rtl::VerilogModule;
// Share the M-AXI suffix vocabulary with the other protocol readers.
use tapa_protocol::{m_axi_ports, m_axi_suffixes, AxiPort, M_AXI_PREFIX};
use tapa_xilinx::connectivity::{parse_slash_config, SlashPorts};
use tapa_xilinx::{
    normalize_hls_report_text, pack_ip, pack_xo as xilinx_pack_xo, DeviceInfo, KernelXmlArgs,
    KernelXmlPort, PackageXoInputs, PackagedIp, PortCategory, ToolRunner,
};

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work::FlowSettings;

use super::kernel_xml_ports::{build_kernel_xml_ports, ring_register_ports};
use super::PackArgs;

pub(super) fn pack(args: &PackArgs, ctx: &CliContext, mut state: WorkState) -> Result<()> {
    let slash = state.graph.target == Target::XilinxSlash;
    if slash {
        state = super::stamp_cosim_port_metadata(state);
    }
    let (partition, projected) = crate::aie::split(&state)?;
    if let (Target::XilinxVitis, Some(graph), None) = (state.graph.target, &partition, &projected) {
        if let Some(plan) = &state.floorplan {
            plan.routed(None).map_err(CliError::Floorplan)?;
        }
        return pack_aie_zip(args, ctx, &state, graph);
    }
    let design = projected.as_ref().unwrap_or(&state.graph);
    super::check_routes(design, state.floorplan.as_ref())?;
    let package = PlPackage {
        work_dir: &ctx.work_dir,
        state: &state,
        design,
        partition: partition.as_ref(),
    };
    let output = args.output_path(if slash { "zip" } else { "xo" });
    ctx.with_tool_runner(|runner| {
        package.write(runner, &output, RtlSource::Published(&args.custom_rtl))
    })?;
    Ok(())
}

fn pack_aie_zip(
    args: &PackArgs,
    ctx: &CliContext,
    state: &WorkState,
    partition: &tapa_ir::AiePartition,
) -> Result<()> {
    let libadf = crate::aie::dir(&ctx.work_dir, "hw").join("libadf.a");
    super::require_file(&libadf, "AI Engine graph (run `tapa synth`)")?;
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

fn validate_slash_top(top: &tapa_ir::Task) -> Result<()> {
    let mut ports = tapa_ir::port::kernel_ports(&top.ports);
    let host_streams: Vec<&str> = ports
        .clone()
        .filter(|port| port.cat.is_stream())
        .map(|port| port.name.as_str())
        .collect();
    if !host_streams.is_empty() {
        return Err(CliError::InvalidArg(format!(
            "the xilinx-slash target does not support host streams at pack time; remove top-level stream port(s) {}",
            host_streams.join(", ")
        )));
    }
    // Once streams are excluded, every remaining argument uses control.
    if ports.next().is_none() {
        return Err(CliError::InvalidArg(
            "the xilinx-slash target requires the ap_ctrl_hs control protocol; the top task must have a scalar or mmap argument"
                .into(),
        ));
    }
    Ok(())
}

fn with_package_inputs<T>(
    package: &PlPackage<'_>,
    device: DeviceInfo,
    rtl_dir: &Path,
    overlays: Option<&[PathBuf]>,
    pack: impl FnOnce(&PackageXoInputs) -> Result<T>,
) -> Result<T> {
    let design = package.design;
    let staged = super::Replacements::stage(package.work_dir, rtl_dir, design, overlays)?;
    let top_task = resolve_top_task(design)?;
    let controls = top_task.control_names(design.target);
    let (module, mut kernel_ports) = project_rtl_ports(
        staged.source(&rtl_dir.join(format!("{}.v", design.top))),
        design,
        &top_task.ports,
        &controls,
    )?;
    let rings = design.rings();
    if !rings.is_empty() {
        let paths = staged.control_paths(&design.top)?;
        let files = paths.iter().map(|dest| {
            let (path, input) = staged.source(dest);
            let text = std::fs::read_to_string(input)
                .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
            Ok((path, text))
        });
        kernel_ports.extend(
            ring_register_ports(&rings, &controls, &kernel_ports, &module, files)
                .map_err(CliError::Codegen)?,
        );
    }
    if kernel_ports.is_empty() {
        return Err(CliError::InvalidArg(format!(
            "top task `{}` has no external ports; cannot emit kernel.xml",
            design.top
        )));
    }
    let aliased = aliased_top(&module, &mut kernel_ports)?;
    let report_paths = if overlays.is_some() && package.state.graph.target == Target::XilinxVitis {
        collect_hls_report_paths(package.work_dir, package.state)?
    } else {
        Vec::new()
    };
    staged.pack(|| {
        let alias_dir = aliased
            .map(|rtl| stage_top(rtl_dir, &design.top, &rtl))
            .transpose()?;
        let hdl_dir = alias_dir.as_ref().map_or(rtl_dir, tempfile::TempDir::path);
        let inputs = PackageXoInputs::builder()
            .hdl_dir(crate::util::utf8(hdl_dir))
            .device_info(device)
            .m_axi_params(tapa_xilinx::AxiParameters::Tapa)
            .kernel_xml(KernelXmlArgs {
                top_name: design.top.clone(),
                ports: kernel_ports,
            })
            .report_paths(report_paths)
            .build();
        pack(&inputs)
    })
}

/// SLASH binds physical M-AXI names. Try the shell's direct names first,
/// then Vivado's aliases from the published top RTL if available. Preserve
/// logical names, including array indices, for the planner.
pub fn slash_bindings(
    text: &str,
    platform: ShellType,
    work: &Path,
    design: &Design,
    interfaces: &[tapa_ir::AxiBus],
) -> std::result::Result<tapa_ir::MemoryBindings, String> {
    let top = design.tasks.get(&design.top);
    let controls = top
        .map(|task| task.control_names(design.target))
        .unwrap_or_default();
    let mut ports = SlashPorts::with_capacity(interfaces.len());
    for interface in interfaces {
        let name = &interface.endpoint.top_port;
        let bus = controls.memory(name);
        ports
            .entry(format!("{M_AXI_PREFIX}{bus}"))
            .or_insert_with(|| Vec::with_capacity(1))
            .push(name.as_str().into());
    }
    let parse = |ports: &SlashPorts<'_>| {
        parse_slash_config(text, &design.top, ports, platform, None).map(|(bindings, _)| bindings)
    };
    parse(&ports).or_else(|original| {
        let (module, mut args) = top
            .and_then(|task| {
                let path = work.join("rtl").join(format!("{}.v", design.top));
                project_rtl_ports((&path, &path), design, &task.ports, &controls).ok()
            })
            .ok_or(original)?;
        // Validate the packaged interfaces, including idle masters, before
        // mapping active banks back to source names. The XML name of an
        // idle src[0] can equal the source name of a different port src_0.
        assign_aliases(&module, &mut args);
        let mut packaged = SlashPorts::with_capacity(args.len());
        for arg in args
            .into_iter()
            .filter(|p| p.category == PortCategory::MAxi)
        {
            packaged
                .entry(format!("{M_AXI_PREFIX}{}", arg.interface()))
                .or_insert_with(|| Vec::with_capacity(1))
                .push(arg.name.into());
        }
        let mut active = BTreeMap::new();
        for (i, binding) in parse(&packaged)?.iter().enumerate() {
            let key = format!("{M_AXI_PREFIX}{}", binding.endpoint.port);
            for (j, name) in ports.get(&key).into_iter().flatten().enumerate() {
                active.insert((design.top.as_str(), name.as_ref()), ((i, j), binding.bank));
            }
        }
        Ok(tapa_ir::MemoryBindings::from_index(active))
    })
}

// Key by protocol prefix and argument. A stream named m_axi_x and the
// master for memory x own disjoint sets of pins on the same RTL module.
type Interface<'a> = (&'static str, &'a str);
type Aliases<'a> = BTreeMap<Interface<'a>, &'a str>;

fn assign_aliases<'a>(module: &VerilogModule, ports: &'a mut [KernelXmlPort]) -> Aliases<'a> {
    use tapa_protocol::{HANDSHAKE_CLK, HANDSHAKE_RST_N, S_AXI_NAME};
    use PortCategory::{IStream, MAxi, OStream};
    // Vivado folds case on bus interfaces and their individual pins.
    // Claim streams first, even for arguments without surviving pins.
    let (masters, streams): (Vec<_>, Vec<_>) = ports
        .iter_mut()
        .filter(|p| matches!(p.category, IStream | OStream | MAxi))
        .partition(|p| p.category == MAxi);
    let mut taken: BTreeMap<_, _> = [HANDSHAKE_CLK, HANDSHAKE_RST_N, "interrupt", S_AXI_NAME]
        .map(|s| (s.to_owned(), None))
        .into();
    let folded = |prefix: &str, name: &str| {
        let mut full = [prefix, name].concat();
        full.make_ascii_lowercase();
        full
    };
    let mut conflicts = Vec::new();
    for (prefix, group) in [("", streams), (M_AXI_PREFIX, masters)] {
        for p in group {
            let name = p.name.as_str();
            if *taken.entry(folded(prefix, name)).or_insert(Some(name)) != Some(name) {
                conflicts.push(((prefix, name), &mut p.port));
            }
        }
    }
    let mut aliases = Aliases::new();
    if conflicts.is_empty() {
        return aliases;
    }
    // Instances and named blocks can also occupy a pin name. Names after
    // a dot belong to another scope, e.g. a child port in a connection.
    let mut member = false;
    taken.extend(module.source_words().filter_map(|word| {
        if std::mem::replace(&mut member, word == ".") {
            return None;
        }
        let (bus, _) = identifier(word).rsplit_once('_')?;
        if !bus.rsplit_once('_')?.1.eq_ignore_ascii_case("tapa") {
            return None;
        }
        Some((bus.to_ascii_lowercase(), None))
    }));
    for (key @ (prefix, name), port) in conflicts {
        if let Some(&alias) = aliases.get(&key) {
            alias.clone_into(port);
        } else {
            *port = format!("{name}_tapa");
            while taken.insert(folded(prefix, port), None).is_some() {
                port.push_str("_tapa");
            }
            aliases.insert(key, port.as_str());
        }
    }
    aliases
}

// Alias only the ports in the packaging copy.
// Kernel argument names, IDs, register addresses and source RTL stay put.
fn aliased_top(module: &VerilogModule, ports: &mut [KernelXmlPort]) -> Result<Option<String>> {
    let aliases = assign_aliases(module, ports);
    if aliases.is_empty() {
        return Ok(None);
    }
    module
        .with_port_aliases(|pin| {
            let (key, suffix, _) = bus_pin(pin)?;
            Some([key.0, aliases.get(&key)?, suffix].concat())
        })
        .map(Some)
        .map_err(|e| CliError::Codegen(e.to_string()))
}

fn stage_top(rtl_dir: &Path, top: &str, rtl: &str) -> Result<tempfile::TempDir> {
    let staged = tempfile::tempdir()?;
    tapa_xilinx::copy_tree(
        &crate::util::utf8(rtl_dir),
        &crate::util::utf8(staged.path()),
    )?;
    crate::state::json::write_bytes_atomic(staged.path(), format!("{top}.v"), rtl.as_bytes())?;
    Ok(staged)
}

fn write_slash_zip(
    output_path: &Path,
    packaged: &PackagedIp,
    report: &Path,
    state: &impl serde::Serialize,
) -> Result<()> {
    super::write_zip(output_path, |zip, destination| {
        super::add_dir_to_zip(zip, &packaged.path(), "impl/ip", destination)?;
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

/// A PL package needs the part and clock recorded by synthesis.
fn resolve_device_settings(work_dir: &Path, flow: &FlowSettings) -> Result<DeviceInfo> {
    let missing = |field: &str| CliError::MissingState {
        name: format!("`{field}` (run `synth` first to populate it)"),
        path: crate::state::work::path_in(work_dir),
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
    (rtl_path, input): (&Path, &Path),
    design: &Design,
    ports: &[tapa_ir::Port],
    controls: &tapa_ir::port::ControlNames<'_>,
) -> Result<(VerilogModule, Vec<KernelXmlPort>)> {
    let source = std::fs::read_to_string(input).map_err(|e| {
        CliError::Codegen(format!(
            "cannot read top RTL `{}` for kernel.xml port projection: {e}",
            rtl_path.display(),
        ))
    })?;
    let module = VerilogModule::parse_task(&source, &design.top).map_err(|e| {
        CliError::Codegen(format!(
            "cannot parse top RTL `{}` for kernel.xml port projection: {e}",
            rtl_path.display(),
        ))
    })?;
    let streams = ports
        .iter()
        .filter(|p| p.ring.is_none() && p.cat.is_stream())
        .flat_map(|p| controls.kernel_arg_names(p, design.target));
    let bases = master_widths(&module, rtl_path, streams)?;
    let ports = build_kernel_xml_ports(design.target, ports, controls, &bases)
        .map_err(|e| CliError::Codegen(format!("top RTL `{}`: {e}", rtl_path.display())))?;
    Ok((module, ports))
}

// Split once at the field boundary, even for a base with underscores.
// External REGION pins can be renamed but have no emitted declaration.
fn bus_pin(name: &str) -> Option<(Interface<'_>, &str, Option<&'static AxiPort>)> {
    let name = identifier(name);
    let (bus, _) = name.rsplit_once('_')?;
    let suffix = &name[bus.len()..];
    if suffix == "_TKEEP"
        || tapa_protocol::axis_ports(false)
            .iter()
            .any(|p| p.suffix == suffix)
    {
        return Some((("", bus), suffix, None));
    }
    let base = bus.strip_prefix(M_AXI_PREFIX)?;
    let pin = m_axi_ports().find(|pin| pin.suffix == suffix);
    (pin.is_some() || m_axi_suffixes().any(|(s, _)| s == suffix)).then_some((
        (M_AXI_PREFIX, base),
        suffix,
        pin,
    ))
}

/// The M-AXI ports the top RTL declares, by base name, each with the width
/// of its data bus when the RTL states one. HLS can round elements up to a
/// power of two bytes, so the element width can differ from the bus width.
fn master_widths<'a>(
    module: &'a VerilogModule,
    rtl_path: &Path,
    streams: impl IntoIterator<Item = String>,
) -> Result<HashMap<&'a str, Option<u32>>> {
    // AXIS names can also start with m_axi_. Consult declarations only
    // when such a pin could be mistaken for an unknown master suffix.
    let streams = std::cell::LazyCell::new(|| streams.into_iter().collect::<BTreeSet<_>>());
    let widths = tapa_rtl::port::Widths::new(&module.parameters);
    let invalid = |e| CliError::Codegen(format!("top RTL `{}`: {e}", rtl_path.display()));
    let mut out = BTreeMap::new();
    for port in &module.ports {
        let (base, pin) = match bus_pin(&port.name) {
            Some(((M_AXI_PREFIX, base), _, pin)) => (base, pin),
            // Keep the drift diagnostic scoped to ordinary identifiers.
            _ if !port.name.starts_with(M_AXI_PREFIX) => continue,
            Some((("", base), _, _)) if streams.contains(base) => continue,
            _ => {
                return Err(CliError::Codegen(format!(
                    "top RTL `{}` has M-AXI port `{}`, whose suffix is not in \
                     tapa_protocol::m_axi_suffixes; add it there so every \
                     reader of the vocabulary agrees",
                    rtl_path.display(),
                    port.name,
                )))
            }
        };
        let bus = out
            .entry(base)
            .or_insert_with(tapa_protocol::AxiWidths::default);
        if let Some(pin) = pin.filter(|pin| pin.tie_off.is_none()) {
            let bits = widths.bits(port);
            port.check_axi(pin, bits).map_err(invalid)?;
            bus.observe(identifier(&port.name), pin.width_rule(), bits)
                .map_err(invalid)?;
        }
    }
    // Check final widths in name order. Projection looks up each master
    // in argument order, including every numbered hmap channel.
    let mut masters = HashMap::with_capacity(out.len());
    for (base, bus) in out {
        masters.insert(base, bus.data_width().map_err(invalid)?);
    }
    Ok(masters)
}

/// Collect HLS reports for the `.xo` under `report/`: the work-dir-level
/// `report.{json,yaml}` at the archive root, plus each task's `.xml` (the
/// primary schema downstream tooling reads) and `.rpt` files. The `.xml` /
/// `.rpt` sources are staged under `<work_dir>/pack_reports/` with work-dir
/// paths scrubbed by [`hls_report_sanitizer`] before they are bundled;
/// [`super::collect_hls_reports`] owns the walk and the per-task
/// `report/<task>/` archive layout.
fn collect_hls_report_paths(
    work_dir: &Path,
    state: &WorkState,
) -> Result<Vec<(Utf8PathBuf, String)>> {
    let staged_root = work_dir.join("pack_reports");
    if staged_root.exists() {
        fs_err::remove_dir_all(&staged_root)?;
    }
    let state_path = crate::state::work::path_in(work_dir);
    super::require_file(&state_path, "typed flow state for the link package")?;
    crate::state::work::store(&staged_root, state)?;
    let mut reports = vec![(
        crate::util::utf8(crate::state::work::path_in(&staged_root)),
        crate::state::work::FILE_NAME.to_owned(),
    )];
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

#[derive(Clone, Copy)]
pub enum RtlSource<'a> {
    /// Apply requested overlays to published RTL and bundle synthesis reports.
    Published(&'a [PathBuf]),
    /// Use the candidate's RTL and plan. Keep controller output under its root.
    Candidate(&'a Path, &'a FloorplanResult),
}

/// The PL projection supplies the ports. AI Engine sidecars and cosimulation
/// state refer to the original design.
pub struct PlPackage<'a> {
    pub work_dir: &'a Path,
    pub state: &'a WorkState,
    pub design: &'a Graph,
    pub partition: Option<&'a AiePartition>,
}

impl PlPackage<'_> {
    pub fn write(
        self,
        runner: &dyn ToolRunner,
        output: &Path,
        source: RtlSource<'_>,
    ) -> Result<Utf8PathBuf> {
        use tapa_xilinx::tools::aie::pl_control;
        let (root, plan, overlays) = match source {
            RtlSource::Published(paths) => {
                (self.work_dir, self.state.floorplan.as_ref(), Some(paths))
            }
            RtlSource::Candidate(root, plan) => (root, Some(plan), None),
        };
        let target = self.state.graph.target;
        let top = resolve_top_task(&self.state.graph)?;
        if target == Target::XilinxSlash {
            validate_slash_top(top)?;
        }
        let device = resolve_device_settings(root, &self.state.flow)?;
        let rtl = root.join("rtl");
        super::require_rtl(&rtl, target)?;
        if target == Target::XilinxSlash {
            let report = self.work_dir.join("report.yaml");
            super::require_file(&report, "TAPA report (run `tapa synth` first)")?;
            super::require_extension(output, "zip", "SLASH package output")?;
            return with_package_inputs(&self, device, &rtl, overlays, |inputs| {
                let packaged = pack_ip(runner, inputs)?;
                write_slash_zip(output, &packaged, &report, &self.state.snapshot(plan))?;
                Ok(crate::util::utf8(output))
            });
        }
        let target_mhz = tapa_xilinx::tools::vitis::target_frequency_mhz(device.clock_period)?;
        let xo = with_package_inputs(&self, device, &rtl, overlays, |inputs| {
            xilinx_pack_xo(runner, inputs, &crate::util::utf8(output)).map_err(Into::into)
        })?;
        let Some((output, partition)) = self.stage_aie_graph(xo.as_std_path())? else {
            return Ok(xo);
        };
        let platform = self.state.flow.platform.as_deref().unwrap_or_default();
        let graph_dir = crate::aie::dir(self.work_dir, "hw");
        let tiles = pl_control::control_tiles(&graph_dir, partition)?;
        let reset = if partition.run_forever {
            pl_control::reset_steps(&graph_dir, &tiles)?
        } else {
            Vec::new()
        };
        // A failed v++ may leave a partial file. Keep it out of the paths
        // that link discovers, including when repacking an existing design.
        let staging = tempfile::tempdir_in(output.parent().unwrap_or_else(|| Path::new(".")))?;
        // Candidates share the compiled graph, but v++ writes sources,
        // compiler scratch and HOME under the job directory.
        let job = pl_control::AiePlControlJob::builder()
            .platform(platform.to_string())
            .target_mhz(target_mhz)
            .work_dir(crate::aie::dir(root, "pl-control"))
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
    fn stage_aie_graph(&self, xo: &Path) -> Result<Option<(PathBuf, &AiePartition)>> {
        let [libadf_out, cfg_out, controller] = tapa_xilinx::tools::vitis::reset_aie_sidecars(xo)?;
        let Some(partition) = self.partition else {
            return Ok(None);
        };
        if self.state.flow.skip_aie {
            log::warn!(
                "no AI Engine graph to package (synthesized with `--skip-aie`): the .xo serves \
                 hybrid cosimulation only"
            );
            return Ok(None);
        }
        let libadf = crate::aie::dir(self.work_dir, "hw").join("libadf.a");
        super::require_file(
            &libadf,
            "AI Engine graph (run `tapa synth` without `--skip-aie`)",
        )?;
        let platform = self.state.flow.platform.as_deref().unwrap_or_default();
        let control = tapa_xilinx::tools::aie::pl_control::required(platform);
        tapa_xilinx::copy_file(&libadf, &libadf_out)?;
        fs_err::write(
            &cfg_out,
            crate::aie::link_config(&self.state.graph.top, partition, control),
        )?;
        log::info!(
            "AI Engine graph: {} and {}",
            libadf_out.display(),
            cfg_out.display()
        );
        Ok(control.then_some((controller, partition)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{arg, state_with_top, top_task, typed_port, vitis_state, zip_bytes};
    use std::io::Read as _;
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

    fn xo_entry(path: &Path, name: &str) -> Option<Vec<u8>> {
        let bytes = fs_err::read(path).expect("read XO");
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("open XO");
        let mut entry = archive.by_name(name).ok()?;
        let mut out = Vec::new();
        entry.read_to_end(&mut out).expect("read XO entry");
        Some(out)
    }

    fn mock_pack_runner() -> MockToolRunner {
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(zip_bytes([("ip/stub.txt", b"stub".as_slice())]));
        runner
    }

    fn aie_state(skip_aie: bool) -> WorkState {
        let n = typed_port("scalar", "n", "int", 32);
        let mut state = vitis_state(
            "Top",
            serde_json::json!({
                "Top": {"level": "upper", "ports": [n],
                    "tasks": {"Add": [{"args": {"n": arg("n", "scalar")}}]}},
                "Add": {"level": "lower", "synth": "aie", "ports": [n]}
            }),
        );
        state.flow.skip_aie = skip_aie;
        state
    }

    fn package<'a>(
        work_dir: &'a Path,
        state: &'a WorkState,
        partition: Option<&'a AiePartition>,
    ) -> PlPackage<'a> {
        PlPackage {
            work_dir,
            state,
            design: &state.graph,
            partition,
        }
    }

    fn write_sidecars(work: &Path, state: &WorkState, xo: &Path) -> Result<Option<PathBuf>> {
        Ok(package(work, state, crate::aie::partition(state)?.as_ref())
            .stage_aie_graph(xo)?
            .map(|(path, _)| path))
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
            let library = dir.path().join("..aie_control.so");
            fs_err::write(&library, "unrelated").unwrap();
            let paths = ["libadf.a", "aie.cfg", "aie_control.xo"]
                .map(|suffix| dir.path().join(format!("..{suffix}")));
            for path in &paths {
                fs_err::write(path, "stale").unwrap();
            }
            if state.flow.skip_aie {
                let old = dir.path().join("aie/hw");
                fs_err::create_dir_all(&old).unwrap();
                fs_err::write(old.join("libadf.a"), "previous").unwrap();
            }
            let result = write_sidecars(dir.path(), &state, &xo);
            if missing {
                assert!(matches!(result, Err(CliError::MissingState { .. })));
            } else {
                assert!(result.unwrap().is_none());
            }
            assert!(paths.iter().all(|p| !p.exists()));
            assert_eq!(fs_err::read(library).unwrap(), b"unrelated");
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
        let output = write_sidecars(dir.path(), &state, &xo)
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
    fn overlapping_interfaces_keep_argument_names_and_pin_directions() {
        use crate::testutil::port;
        use tapa_ir::ArgCategory::{Istream, Mmap, Ostream};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Top.v");
        let rtl = r"module Helper(input [127:0] m_axi_A_RDATA,
                         input m_axi_A_tapa_tapa_tapa_ARVALID); endmodule
                      (* keep_hierarchy = 1 *) module Top(input [3:0] m_axi_a_ARREGION,
                      input signed [31:0] m_axi_A_RDATA, output [3:0] m_axi_A_AWREGION,
                      output reg m_axi_A_ARVALID, event_seen, output m_axi_A_tapa_ARVALID, input [63:0] \m_axi_b_RDATA ,
                      input wire [31:0] m_axi_b_TDATA, output wire [31:0] m_axi_B_TDATA,
                      output wire [3:0] m_axi_B_TKEEP, input wire s_axi_control_TREADY);
                      Helper m_axi_A_tapa_tapa_ARVALID(
                        .m_axi_A_RDATA({4{m_axi_A_RDATA}}), .m_axi_A_tapa_tapa_tapa_ARVALID(1'b0));
                      wire [31:0] sign_mask = m_axi_A_RDATA >>> 31;
                      always @* {m_axi_A_ARVALID, event_seen} = sign_mask[1:0];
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
            port("m_axi_B", Ostream, "int", 32),
            port("s_axi_control", Ostream, "int", 32),
            // The name is taken even though no pin of this bus survived.
            port("b_tapa", Mmap, "long long*", 64),
        ];
        state.graph.tasks.get_mut("Top").unwrap().ports = args.into();
        let top = &state.graph.tasks["Top"];
        let (module, mut ports) = project_rtl_ports(
            (&path, &path),
            &state.graph,
            &top.ports,
            &top.control_names(state.graph.target),
        )
        .unwrap();
        let bases = master_widths(&module, &path, ["m_axi_b".into(), "m_axi_B".into()]).unwrap();
        assert_eq!(
            bases.into_keys().collect::<BTreeSet<_>>(),
            ["A", "A_tapa", "a", "b"].into()
        );
        let aliased = aliased_top(&module, &mut ports).unwrap().unwrap();
        let staged = stage_top(dir.path(), "Top", &aliased).unwrap();
        assert_eq!(ports[3].port, "b_tapa_tapa_tapa");
        assert_eq!(ports[3].width, 64);
        assert_eq!(ports[4].name, "m_axi_b");
        assert_eq!(ports[5].name, "m_axi_B");
        assert_eq!(ports[5].port, "m_axi_B_tapa_tapa");
        assert_eq!(ports[6].port, "s_axi_control_tapa");
        assert_eq!(ports[1].name, "A");
        assert_eq!(ports[1].port, "A_tapa_tapa_tapa");
        assert_eq!(fs_err::read_to_string(path).unwrap(), rtl);
        let src = fs_err::read_to_string(staged.path().join("Top.v")).unwrap();
        assert!(src.starts_with(rtl.split_once("Top(").unwrap().0));
        assert!(src.contains("input wire [31:0] m_axi_b_TDATA"));
        assert!(src.contains("assign m_axi_B_tapa_tapa_TDATA = m_axi_B_TDATA;"));
        assert!(src.contains("assign m_axi_B_tapa_tapa_TKEEP = m_axi_B_TKEEP;"));
        assert!(src.contains("assign s_axi_control_TREADY = s_axi_control_tapa_TREADY;"));
        assert!(src.contains("output wire m_axi_A_tapa_tapa_tapa_ARVALID, output reg event_seen"));
        assert!(src.contains("wire signed [31:0] m_axi_A_RDATA;"));
        assert!(src.contains("reg m_axi_A_ARVALID;"));
        assert!(src.contains("wire [31:0] sign_mask = m_axi_A_RDATA >>> 31;"));
        assert!(src.contains(r"assign \m_axi_b_RDATA  = m_axi_b_tapa_tapa_tapa_RDATA;"));
        assert!(src.contains("assign m_axi_A_RDATA = m_axi_A_tapa_tapa_tapa_RDATA;"));
        assert!(src.contains("assign m_axi_A_tapa_tapa_tapa_AWREGION = m_axi_A_AWREGION;"));
        assert!(src.contains("assign m_axi_A_AWREGION = m_axi_A_RDATA[3:0];"));
    }

    #[test]
    fn m_axi_projection_checks_compact_pins() {
        let path = Path::new("Top.v");
        let source = "module Top #(parameter BUS = 128) (\
            output [63:0] m_axi_a_ARADDR, output [7:0] m_axi_a_ARLEN, \
            output [2:0] m_axi_a_ARID, input [2:0] m_axi_a_RID, \
            output [BUS/8-1:0] m_axi_a_WSTRB, \
            input [BUS-1:0] m_axi_a_RDATA, output [2*64-1:0] m_axi_a_WDATA, \
            input [2*64-1:0] m_axi_b_RDATA, output [127:0] m_axi_b_WDATA, \
            input [2*64-1:0] m_axi_c_RDATA); endmodule";
        let module = VerilogModule::parse(source).unwrap();
        let bases = master_widths(&module, path, []).unwrap();
        assert_eq!(bases["a"], Some(128));
        assert_eq!(bases["b"], Some(128));
        assert_eq!(bases["c"], Some(128));

        for (old, new, pin) in [
            ("[63:0]", "[31:0]", "ARADDR"),
            ("[7:0]", "[3:0]", "ARLEN"),
            ("[2:0] m_axi_a_RID", "m_axi_a_RID", "RID"),
            ("BUS/8", "BUS/16", "WSTRB"),
            ("2*64", "$bits(int)*4", "WDATA"),
            ("input [BUS-1:0]", "output [BUS-1:0]", "RDATA"),
        ] {
            let module = VerilogModule::parse(&source.replace(old, new)).unwrap();
            let error = master_widths(&module, path, []).unwrap_err();
            assert!(
                error.to_string().contains(&format!("m_axi_a_{pin}")),
                "{error}"
            );
        }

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
                "module Top(output m_axi_a_ARVALID, input {pin}); endmodule"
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
        let runner = mock_pack_runner();

        let state = packaging_state();
        let plan = crate::testutil::mock_floorplan_result("u280", (2, 3));
        let output = package(dir.path(), &state, None)
            .write(&runner, &xo_path, RtlSource::Candidate(dir.path(), &plan))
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
        write_prepared_rtl(dir.path());
        fs_err::write(dir.path().join("report.yaml"), "normal: report\n").expect("write report");
        let mut state = packaging_state();
        let top = state.graph.tasks.get_mut("Top").unwrap();
        top.self_area = Some(tapa_ir::Area::default());
        top.total_area = Some(tapa_ir::Area::default());
        crate::state::work::store(dir.path(), &state).unwrap();
        assert_eq!(crate::state::work::load(dir.path()).unwrap(), state);
        let xo_path = dir.path().join("normal.xo");
        let runner = mock_pack_runner();
        let old_graph = xo_path.with_extension("libadf.a");
        fs_err::write(&old_graph, "old graph").unwrap();
        package(dir.path(), &state, None)
            .write(&runner, &xo_path, RtlSource::Published(&[]))
            .expect("package normal output");
        assert!(!old_graph.exists());

        assert_eq!(
            xo_entry(&xo_path, "report.yaml"),
            Some(b"normal: report\n".to_vec()),
        );
        let json = xo_entry(&xo_path, crate::state::work::FILE_NAME).unwrap();
        assert_eq!(json, crate::state::work::to_bytes(&state).unwrap());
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
        let runner = mock_pack_runner();
        write_prepared_rtl(work);
        let xo = package(work, &state, None)
            .write(&runner, &requested, RtlSource::Published(&[]))
            .unwrap();
        assert_eq!(xo, published);
        assert!(xo.is_file() && !old_graph.exists());
        assert_eq!(fs_err::read(&unrelated).unwrap(), b"keep");
    }

    #[test]
    fn rejected_packages_leave_custom_rtl_unapplied() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = write_prepared_rtl(dir.path());
        let top_rtl = rtl_dir.join("Top.v");
        let original = fs_err::read(&top_rtl).expect("read original RTL");
        let replacement = dir.path().join("Top.v");
        fs_err::write(&replacement, "module Top; endmodule\n").expect("write replacement");
        let mut state = packaging_state();
        state.graph.tasks.remove("Top");
        let helper = dir.path().join("Helper.v");
        fs_err::write(&helper, "module Helper; endmodule").unwrap();
        let args = PackArgs {
            output: Some(dir.path().join("out")),
            custom_rtl: vec![replacement, helper],
        };
        let ctx = crate::testutil::ctx_at(dir.path());

        let error = pack(&args, &ctx, state.clone())
            .expect_err("invalid state must fail before applying an RTL overlay");

        assert!(matches!(error, CliError::Codegen(_)));
        assert_eq!(
            fs_err::read(&top_rtl).expect("read RTL after failure"),
            original
        );

        // The public SLASH path must reject bad device settings before
        // replacing Top.v or diagnosing the absent synthesis report.
        let reject = |state: &WorkState| {
            crate::state::work::store(dir.path(), state).unwrap();
            let error = super::super::run(&args, &ctx).expect_err("invalid device");
            assert_eq!(fs_err::read(&top_rtl).unwrap(), original);
            error
        };
        let mut state = packaging_state();
        state.graph.target = Target::XilinxSlash;
        state.flow.clock_period = Some(ClockPeriod::ZERO);
        let error = reject(&state);
        assert!(
            matches!(error, CliError::InvalidArg(ref message)
                if message.contains("clock period") && message.contains("tapa synth")),
            "got {error}",
        );
        state.flow.clock_period = None;
        assert!(
            matches!(reject(&state), CliError::MissingState { name, .. } if name.contains("clock_period"))
        );
        state.flow.part_num = None;
        assert!(
            matches!(reject(&state), CliError::MissingState { name, .. } if name.contains("part_num"))
        );

        // Vivado receives both overlays under their final names. If it
        // fails, restore the original top and remove the added helper.
        let state = packaging_state();
        crate::state::work::store(dir.path(), &state).unwrap();
        let source = RtlSource::Published(&args.custom_rtl);
        let runner = MockToolRunner::new();
        runner.push_failure("vivado", 19, "package failed");
        let error = package(dir.path(), &state, None)
            .write(&runner, &args.output_path("xo"), source)
            .unwrap_err();
        assert!(error.to_string().contains("package failed"), "{error}");
        assert_eq!(fs_err::read(&top_rtl).unwrap(), original);
        assert!(!rtl_dir.join("Helper.v").exists());

        // Exercise each packer directly. The public dispatcher also blocks
        // all overlays on an active plan before it selects a target.
        let mut state = crate::testutil::unrouted_vadd_state();
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        let top = state.graph.tasks.get_mut("VecAdd").unwrap();
        top.ports.push(crate::testutil::port(
            "n",
            tapa_ir::ArgCategory::Scalar,
            "int",
            32,
        ));
        fs_err::write(dir.path().join("report.yaml"), "").unwrap();
        for target in [Target::XilinxVitis, Target::XilinxSlash, Target::XilinxHls] {
            state.graph.target = target;
            let error = match target {
                Target::XilinxVitis | Target::XilinxSlash => pack(&args, &ctx, state.clone()),
                Target::XilinxHls => super::super::pack_hls_zip(&args, &ctx, state.clone()),
            }
            .expect_err("unrouted crossing");
            assert!(matches!(error, CliError::Floorplan(_)), "{error}");
            assert_eq!(fs_err::read(&top_rtl).unwrap(), original, "{target:?}");
        }

        // The last source for each filename determines the packaged interface,
        // even when that source is the original file.
        let state = packaging_state();
        crate::state::work::store(dir.path(), &state).unwrap();
        fs_err::write(&args.custom_rtl[0], "module Helper; endmodule\n").unwrap();
        let run = |paths: &[PathBuf]| {
            package(dir.path(), &state, None).write(
                &mock_pack_runner(),
                &dir.path().join("checked.xo"),
                RtlSource::Published(paths),
            )
        };
        let error = run(&args.custom_rtl).expect_err("missing Top").to_string();
        assert!(
            error.contains("Helper") && error.contains(&args.custom_rtl[0].display().to_string()),
            "{error}"
        );
        assert_eq!(fs_err::read(&top_rtl).unwrap(), original);
        run(&[args.custom_rtl[0].clone(), top_rtl.clone()]).unwrap();
        assert_eq!(fs_err::read(&top_rtl).unwrap(), original);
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
        let package = PackagedIp {
            work_dir: tempfile::tempdir().unwrap(),
            hls_data: "{\"Args\":{}}\n".into(),
            kernel_xml: "<root/>\n".into(),
        };
        let ip_dir = package.path();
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
        let error = pack(&args, &ctx, state.clone()).expect_err("host stream must fail");
        assert!(error.to_string().contains("host streams"), "{error}");
        assert!(error.to_string().contains("input"), "{error}");

        let ports = &mut state.graph.tasks.get_mut("Top").unwrap().ports;
        let array = ports.last_mut().unwrap();
        array.cat = tapa_ir::ArgCategory::Istreams;
        array.chan_count = Some(0);
        let empty = array.clone();
        validate_slash_top(&state.graph.tasks["Top"]).expect("no physical stream");

        for ports in [vec![empty], vec![]] {
            state.graph.tasks.get_mut("Top").unwrap().ports = ports;
            let error = pack(&args, &ctx, state.clone()).expect_err("ap_ctrl_none must fail");
            assert!(error.to_string().contains("ap_ctrl_hs"), "{error}");
        }
    }
}
