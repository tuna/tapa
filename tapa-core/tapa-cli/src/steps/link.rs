//! Hardware or simulation linking of a packaged TAPA kernel: an `.xo`, or
//! the `.zip` of a top on the AI Engine, for Vitis; a `.zip` for SLASH.

use super::pack::require_extension;
use crate::context::CliContext;
use crate::error::{CliError, Result};
use clap::Parser;
use std::path::{Path, PathBuf};
use tapa_ir::vbin::ShellType;
use tapa_ir::{Target, WorkState};
use tapa_xilinx::tools::aie::link::AieLinkJob;
use tapa_xilinx::tools::slash::{SlashLinkJob, SlashLinkMode};
use tapa_xilinx::try_utf8;
use tapa_xilinx::{
    run_vitis_link, target_frequency_mhz, LinkOutput, ToolRunner, VitisLinkJob, VitisLinkMode,
};

#[derive(Debug, Parser)]
pub struct LinkArgs {
    /// Packaged TAPA kernel: `.xo` for Vitis, or `.zip` when the top runs on
    /// the AI Engine; `.zip` for SLASH.
    #[arg(long)]
    pub package: PathBuf,
    /// Target-specific connectivity configuration (`--config` for Vitis).
    #[arg(long)]
    pub connectivity: Option<PathBuf>,
    /// Hardware bitstream (`.xclbin`) or SLASH hardware/simulation VBIN output.
    #[arg(short, long)]
    pub output: PathBuf,
    #[command(flatten)]
    pub programs: ToolPrograms,
    /// Requested clock in MHz; defaults to the packaged flow's synthesized clock.
    #[arg(long)]
    pub clock_mhz: Option<u32>,
    #[arg(short, long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..))]
    pub jobs: u32,
    /// TAPA floorplan constraints to apply during implementation.
    #[arg(long)]
    pub floorplan_xdc: Option<PathBuf>,
    /// Produce a SLASH simulation vbin or a Vitis hardware emulation
    /// (`hw_emu`) xclbin for an embedded AI Engine design.
    #[arg(long)]
    pub sim: bool,
}

/// The tool-host programs a link runs. Each belongs to one backend, and
/// naming one for the other backend is an error rather than a flag that is
/// silently ignored.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct ToolPrograms {
    /// SLASH linker on the tool host [default: slashkit]; `xilinx-slash` only.
    #[arg(long)]
    pub slashkit: Option<String>,
    /// Vivado on the tool host [default: vivado]; `xilinx-slash` only.
    #[arg(long)]
    pub vivado: Option<String>,
    /// Vitis linker/packager on the tool host [default: v++]; `xilinx-vitis` only.
    #[arg(long)]
    pub vpp: Option<String>,
}

impl ToolPrograms {
    /// HLS floorplanning accepts the Vitis programs even without a link.
    pub(crate) fn validate(&self, target: Target) -> Result<()> {
        use Target::{XilinxSlash, XilinxVitis};
        let backend = match target {
            XilinxSlash => XilinxSlash,
            XilinxVitis | Target::XilinxHls => XilinxVitis,
        };
        for (flag, value, owner) in [
            ("--slashkit", &self.slashkit, XilinxSlash),
            ("--vivado", &self.vivado, XilinxSlash),
            ("--vpp", &self.vpp, XilinxVitis),
        ] {
            if owner != backend && value.is_some() {
                return Err(CliError::InvalidArg(format!(
                    "`{flag}` names a `{}` program, but this design targets `{}`",
                    owner.as_str(),
                    backend.as_str()
                )));
            }
        }
        Ok(())
    }

    fn vitis(&self) -> Result<&str> {
        self.validate(Target::XilinxVitis)?;
        Ok(self.vpp.as_deref().unwrap_or("v++"))
    }
}

#[derive(Debug)]
pub(crate) enum LinkPlan {
    Vitis(VitisLinkJob),
    /// A top on the AI Engine: the graph alone, from the package's entries.
    Aie(AieLinkJob),
    Slash(SlashLinkJob),
}

pub fn run(args: &LinkArgs, ctx: &CliContext) -> Result<()> {
    let plan = read_package_plan(args, &ctx.work_dir)?;
    let output = ctx.with_tool_runner(|runner| run_plan(runner, &plan))?;
    // Each backend records the clock its bitstream runs at and warns when it
    // missed the request; the result line reports both with the routed timing.
    match plan {
        LinkPlan::Vitis(job) if job.mode == VitisLinkMode::HardwareEmulation => {
            log::info!(
                "Vitis hardware emulation link produced {} and {}",
                output.bitstream,
                tapa_xilinx::tools::aie::link::xsa(&output.bitstream)
            );
        }
        LinkPlan::Vitis(_) => log::info!("{}", link_summary("Vitis", &output)),
        LinkPlan::Aie(job) => log::info!(
            "AI Engine link produced {}, with no PL kernel, and {}",
            output.bitstream,
            tapa_xilinx::tools::aie::link::xsa(&job.output_xclbin)
        ),
        LinkPlan::Slash(_) => log::info!("{}", link_summary("SLASH", &output)),
    }
    Ok(())
}

/// The result line of a link: the clock the bitstream records, the request,
/// and the routed kernel timing whenever the link produced one.
fn link_summary(backend: &str, output: &LinkOutput) -> String {
    use std::fmt::Write as _;
    let mut line = format!(
        "{backend} link produced {} at {:.6} MHz (requested {} MHz)",
        output.bitstream, output.recorded_mhz, output.requested_mhz,
    );
    if let Some(timing) = &output.timing {
        write!(
            line,
            "; routed kernel WNS {:.3} ns, Fmax {:.3} MHz",
            timing.kernel.wns_ns, timing.kernel.fmax_mhz
        )
        .expect("write String");
    }
    line
}

pub(crate) fn run_plan(runner: &dyn ToolRunner, plan: &LinkPlan) -> Result<LinkOutput> {
    match plan {
        LinkPlan::Vitis(job) => Ok(run_vitis_link(runner, job)?),
        LinkPlan::Aie(job) => Ok(tapa_xilinx::tools::aie::link::link(runner, job)?),
        LinkPlan::Slash(job) => Ok(tapa_xilinx::tools::slash::link(runner, job)?),
    }
}

fn plan_link(args: &LinkArgs, work_dir: &Path, state: &WorkState) -> Result<LinkPlan> {
    let target_mhz = match args.clock_mhz {
        Some(0) => {
            return Err(CliError::InvalidArg(
                "link clock must be greater than zero".into(),
            ));
        }
        Some(target) => target,
        None => {
            let period = state.flow.clock_period.ok_or_else(|| {
                CliError::InvalidArg(
                    "link requires `--clock-mhz` or a packaged synthesized flow clock period"
                        .into(),
                )
            })?;
            target_frequency_mhz(period).map_err(|error| CliError::InvalidArg(error.to_string()))?
        }
    };
    let work = work_dir.join("link");
    let (partition, projected) = match state.graph.target {
        // Only a connectivity rewrite needs the projected PL port names.
        Target::XilinxVitis if args.connectivity.is_some() => crate::aie::split(state)?,
        Target::XilinxVitis => (crate::aie::partition(state)?, None),
        Target::XilinxHls | Target::XilinxSlash => (None, None),
    };
    match state.graph.target {
        Target::XilinxVitis => {
            if partition
                .as_ref()
                .is_some_and(tapa_ir::AiePartition::graph_only)
            {
                require_extension(&args.package, "zip", "AI Engine package")?;
                return plan_aie_link(args, &try_utf8(work)?, state);
            }
            if args.package.extension().is_some_and(|ext| ext == "zip") {
                return Err(CliError::InvalidArg(format!(
                    "`{}` has a PL kernel. Please link its `.xo`",
                    args.package.display()
                )));
            }
            if args.sim && partition.is_none() {
                return Err(CliError::InvalidArg(
                    "`--sim` requires the `xilinx-slash` target or a Vitis package with AI Engine tasks".into(),
                ));
            }
            if partition.is_some() && state.flow.skip_aie {
                return Err(CliError::InvalidArg(
                    "a mixed XO built with `--skip-aie` serves hybrid cosimulation only. \
                     Rebuild the graph with `tapa synth --aie-only` and rerun `tapa pack`."
                        .into(),
                ));
            }
            require_extension(&args.package, "xo", "Vitis package")?;
            require_extension(&args.output, "xclbin", "Vitis link output")?;
        }
        Target::XilinxSlash => {
            require_extension(&args.package, "zip", "SLASH package")?;
            require_extension(&args.output, "vbin", "SLASH link output")?;
        }
        Target::XilinxHls => {}
    }
    let target = PlTarget::resolve(state, &args.programs, target_mhz, args.jobs)?;
    let mut plan = target.plan(
        projected.as_ref().unwrap_or(&state.graph),
        &work,
        try_utf8(&args.package)?,
        &args.output,
        args.connectivity.as_deref(),
        args.floorplan_xdc.as_deref(),
    )?;
    match (args.sim, &mut plan) {
        (true, LinkPlan::Slash(job)) => job.mode = SlashLinkMode::Simulation,
        (true, LinkPlan::Vitis(job)) => job.mode = VitisLinkMode::HardwareEmulation,
        (false, LinkPlan::Vitis(job)) if partition.is_some() => {
            job.mode = VitisLinkMode::WithAie { pl_control: false }
        }
        _ => {}
    }
    Ok(plan)
}

/// A PL implementation has exactly one toolchain and platform. A remote
/// Vitis platform may be unknown locally, in which case v++ resolves it.
#[derive(Debug)]
pub(crate) enum PlBackend {
    Vitis {
        platform: String,
        vpp: String,
        versal: bool,
    },
    Slash {
        platform: ShellType,
        slashkit: String,
        vivado: String,
    },
}

#[derive(Debug)]
pub(crate) struct PlTarget {
    pub backend: PlBackend,
    pub target_mhz: u32,
    pub jobs: u32,
}

impl PlTarget {
    pub fn resolve(
        state: &WorkState,
        programs: &ToolPrograms,
        target_mhz: u32,
        jobs: u32,
    ) -> Result<Self> {
        let backend = match state.graph.target {
            Target::XilinxVitis => PlBackend::Vitis {
                platform: vitis_platform(state)?,
                versal: state.flow.versal.ok_or_else(|| {
                    CliError::InvalidArg(
                        "Vitis PL implementation requires `flow.versal`. Rerun `tapa synth \
                         --platform <name>` and rebuild any `.xo` with `tapa pack`."
                            .into(),
                    )
                })?,
                vpp: programs.vitis()?.into(),
            },
            Target::XilinxSlash => {
                programs.validate(Target::XilinxSlash)?;
                PlBackend::Slash {
                    platform: slash_platform(state)?,
                    slashkit: programs.slashkit.as_deref().unwrap_or("slashkit").into(),
                    vivado: programs.vivado.as_deref().unwrap_or("vivado").into(),
                }
            }
            Target::XilinxHls => return Err(CliError::InvalidArg(
                "`tapa link` requires a package persisted for `xilinx-vitis` or `xilinx-slash`; \
                 `xilinx-hls` has no link backend"
                    .into(),
            )),
        };
        Ok(Self {
            backend,
            target_mhz,
            jobs,
        })
    }

    /// Bind the run-specific files, using the same layout for a standalone
    /// link and each isolated candidate in a floorplan sweep.
    pub fn plan(
        &self,
        design: &tapa_ir::TaskGraph,
        work: &Path,
        package: camino::Utf8PathBuf,
        output: &Path,
        connectivity: Option<&Path>,
        xdc: Option<&Path>,
    ) -> Result<LinkPlan> {
        let work_dir = try_utf8(work)?;
        let output = try_utf8(output)?;
        let floorplan_xdc = xdc.map(try_utf8).transpose()?;
        let config = connectivity.map(try_utf8).transpose()?;
        match &self.backend {
            PlBackend::Vitis {
                platform,
                versal,
                vpp,
            } => Ok(LinkPlan::Vitis(
                VitisLinkJob::builder()
                    .kernel_name(design.top.clone())
                    .memory_aliases(
                        config
                            .as_ref()
                            .and_then(|_| design.tasks.get(&design.top))
                            .map(|task| task.control_names(design.target))
                            .unwrap_or_default()
                            .into_memory_aliases(),
                    )
                    .xo(package)
                    .platform(platform.clone())
                    .target_mhz(self.target_mhz)
                    .work_dir(work_dir)
                    .output_xclbin(output)
                    .versal(*versal)
                    .vivado_threads(self.jobs)
                    .vpp(vpp.clone())
                    .floorplan_xdc(floorplan_xdc)
                    .connectivity_config(config)
                    .build(),
            )),
            PlBackend::Slash {
                platform,
                slashkit,
                vivado,
            } => Ok(LinkPlan::Slash(SlashLinkJob {
                platform: *platform,
                package,
                config: config.ok_or_else(|| {
                    CliError::InvalidArg("SLASH link requires `--connectivity <config.cfg>`".into())
                })?,
                output,
                work_dir,
                slashkit: slashkit.clone(),
                vivado: vivado.clone(),
                jobs: self.jobs,
                target_mhz: self.target_mhz,
                floorplan_xdc,
                mode: SlashLinkMode::Hardware,
            })),
        }
    }
}

/// The platform persisted by `tapa synth`, which every Vitis link needs.
fn vitis_platform(state: &WorkState) -> Result<String> {
    state.flow.platform.clone().ok_or_else(|| {
        CliError::InvalidArg(
            "Vitis link requires a platform in the packaged flow state; rerun `tapa synth \
             --platform`"
                .into(),
        )
    })
}

/// The link of a top on the AI Engine, whose package is a `.zip`.
fn plan_aie_link(args: &LinkArgs, work: &camino::Utf8Path, state: &WorkState) -> Result<LinkPlan> {
    require_extension(&args.output, "xclbin", "Vitis link output")?;
    let platform = vitis_platform(state)?;
    let vpp = args.programs.vitis()?;
    let output = try_utf8(&args.output)?;
    let work = tapa_xilinx::tools::aie::link::archive_work_dir(
        &args.package,
        [args.connectivity.as_deref(), args.floorplan_xdc.as_deref()]
            .into_iter()
            .flatten(),
        work,
        &output,
        [crate::aie::PACKAGE_LIBADF, crate::aie::PACKAGE_ARGUMENTS],
    )?;
    Ok(LinkPlan::Aie(
        AieLinkJob::builder()
            .platform(platform)
            .emulation(args.sim)
            .vivado_threads(args.jobs)
            .libadf(work.join(crate::aie::PACKAGE_LIBADF))
            .arguments(work.join(crate::aie::PACKAGE_ARGUMENTS))
            .work_dir(work)
            .output_xclbin(output)
            .vpp(vpp.into())
            .build(),
    ))
}

pub(crate) fn slash_platform(state: &WorkState) -> Result<ShellType> {
    let platform = state
        .flow
        .platform
        .as_deref()
        .and_then(ShellType::from_platform)
        .ok_or_else(|| {
            CliError::InvalidArg(
                "SLASH requires a known shell platform; rerun `tapa synth --platform`".into(),
            )
        })?;
    if state.flow.part_num.as_deref() != Some(ShellType::PART_NUM) {
        return Err(CliError::InvalidArg(format!(
            "SLASH platform {} requires part {}",
            platform.platform_name(),
            ShellType::PART_NUM
        )));
    }
    Ok(platform)
}

/// Read the plan and any AI Engine inputs from the same package. Stage
/// both entries before publishing either, so a malformed archive cannot
/// leave a new graph paired with an old argument list.
fn read_package_plan(args: &LinkArgs, work_dir: &Path) -> Result<LinkPlan> {
    let package = &args.package;
    let file = fs_err::File::open(package)?;
    let mut archive = tapa_xilinx::open_archive(&file).map_err(|error| {
        CliError::Archive(format!(
            "cannot open link package `{}` as a ZIP archive: {error}",
            package.display()
        ))
    })?;
    let entry = archive
        .by_name(crate::state::work::FILE_NAME)
        .map_err(|error| {
            CliError::Archive(format!(
                "link package `{}` has no `{}` entry with its typed flow target: {error}",
                package.display(),
                crate::state::work::FILE_NAME
            ))
        })?;
    let state = WorkState::from_json(&std::io::read_to_string(entry)?)?;
    let plan = plan_link(args, work_dir, &state)?;
    if let LinkPlan::Aie(job) = &plan {
        let mut staged = Vec::new();
        for (name, path) in [
            (crate::aie::PACKAGE_LIBADF, &job.libadf),
            (crate::aie::PACKAGE_ARGUMENTS, &job.arguments),
        ] {
            let mut entry = archive.by_name(name).map_err(|error| {
                CliError::Archive(format!(
                    "link package `{}` has no `{name}`: {error}",
                    package.display()
                ))
            })?;
            let mut temp = crate::state::json::staging_file_in(job.work_dir.as_std_path())?;
            std::io::copy(&mut entry, temp.as_file_mut())?;
            staged.push((temp, path));
        }
        for (temp, path) in staged {
            fs_err::rename(temp.path(), path)?;
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{arg, state_with_top, top_task, typed_port, vitis_state, zip_bytes};
    use tapa_ir::{ClockPeriod, TaskLevel};

    fn args(package: &str, output: &str) -> LinkArgs {
        args_with(package, output, &[])
    }

    fn args_with(package: &str, output: &str, programs: &[&str]) -> LinkArgs {
        let mut argv = vec![
            "link",
            "--package",
            package,
            "--connectivity",
            "config.cfg",
            "-o",
            output,
            "--clock-mhz",
            "300",
            "--jobs",
            "3",
        ];
        argv.extend_from_slice(programs);
        LinkArgs::try_parse_from(argv).expect("parse link args")
    }

    const VITIS_PROGRAMS: &[&str] = &["--vpp", "vpp-custom"];
    const SLASH_PROGRAMS: &[&str] = &["--slashkit", "slash-custom", "--vivado", "vivado-custom"];

    fn state(target: Target) -> WorkState {
        let mut state = state_with_top(target, top_task(TaskLevel::Lower));
        if target == Target::XilinxSlash {
            state.flow.platform = Some("slash_v80_service".into());
            state.flow.part_num = Some("xcv80-lsva4737-2MHP-e-S".into());
        } else {
            state.flow.platform = Some("platform_from_package".into());
            state.flow.versal = Some(false);
        }
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state
    }

    #[test]
    fn parses_vitis_and_slash_tool_flags() {
        let parsed = args_with(
            "Top.xo",
            "Top.xclbin",
            &[VITIS_PROGRAMS, SLASH_PROGRAMS].concat(),
        );
        assert_eq!(parsed.package, PathBuf::from("Top.xo"));
        assert_eq!(parsed.clock_mhz, Some(300));
        assert_eq!(parsed.programs.vpp.as_deref(), Some("vpp-custom"));
        assert_eq!(parsed.programs.slashkit.as_deref(), Some("slash-custom"));
        assert_eq!(parsed.programs.vivado.as_deref(), Some("vivado-custom"));
        assert_eq!(parsed.jobs, 3);
    }

    /// v80.md: a mismatch between the program flags and the target is an
    /// error in either direction, never a silently ignored flag.
    #[test]
    fn a_program_flag_for_the_other_backend_is_an_error() {
        let error = plan_link(
            &args_with("Top.xo", "Top.xclbin", &["--slashkit", "slash-custom"]),
            Path::new("/work"),
            &state(Target::XilinxVitis),
        )
        .expect_err("--slashkit on a Vitis link");
        assert!(error.to_string().contains("`--slashkit`"), "{error}");
        let error = plan_link(
            &args_with("Top.zip", "Top.vbin", VITIS_PROGRAMS),
            Path::new("/work"),
            &state(Target::XilinxSlash),
        )
        .expect_err("--vpp on a SLASH link");
        assert!(error.to_string().contains("`--vpp`"), "{error}");

        let LinkPlan::Vitis(job) = plan_link(
            &args("Top.xo", "Top.xclbin"),
            Path::new("/work"),
            &state(Target::XilinxVitis),
        )
        .expect("defaults") else {
            panic!("expected Vitis plan");
        };
        assert_eq!(job.vpp, "v++");
    }

    #[test]
    fn slash_profiles_agree_with_floorplan_interfaces_and_reach_link_jobs() {
        for platform in ShellType::ALL {
            let name = platform.platform_name();
            assert_eq!(ShellType::from_platform(name), Some(platform));
            let device = tapa_floorplan::device::select_device(ShellType::PART_NUM, Some(platform))
                .expect("table");
            for (kind, count) in [("HBM", ShellType::HBM_PORTS), ("DDR", platform.ddr_ports())] {
                for index in 0..count {
                    assert_eq!(
                        device.slots_with_tag(&format!("{kind}[{index}]")).count(),
                        1
                    );
                }
                assert_eq!(
                    device.slots_with_tag(&format!("{kind}[{count}]")).count(),
                    0
                );
            }
            let mut state = state(Target::XilinxSlash);
            state.flow.platform = Some(name.into());
            let plan = plan_link(&args("Top.zip", "Top.vbin"), Path::new("/work"), &state)
                .expect("link plan");
            let LinkPlan::Slash(job) = plan else {
                panic!("SLASH job")
            };
            assert_eq!(job.platform, platform);
        }
    }

    #[test]
    fn vitis_plan_uses_packaged_flow_metadata_and_full_mode() {
        let mut parsed = args_with("Top.xo", "Top.xclbin", VITIS_PROGRAMS);
        parsed.clock_mhz = None;
        let plan = plan_link(&parsed, Path::new("/work"), &state(Target::XilinxVitis))
            .expect("Vitis plan");
        let LinkPlan::Vitis(job) = plan else {
            panic!("expected Vitis plan");
        };
        assert_eq!(job.mode, VitisLinkMode::Full);
        assert_eq!(job.platform, "platform_from_package");
        assert_eq!(job.kernel_name, "Top");
        assert_eq!(job.target_mhz, 300);
        assert_eq!(job.vpp, "vpp-custom");
        assert_eq!(job.vivado_threads, 3);
    }

    #[test]
    fn slash_plan_preserves_sim_and_rejects_it_for_pl_only_vitis() {
        let mut parsed = args_with("Top.zip", "Top.sim.vbin", SLASH_PROGRAMS);
        parsed.sim = true;
        let plan = plan_link(&parsed, Path::new("/work"), &state(Target::XilinxSlash))
            .expect("SLASH plan");
        let LinkPlan::Slash(job) = plan else {
            panic!("expected SLASH plan");
        };
        assert_eq!(job.mode, SlashLinkMode::Simulation);
        assert_eq!(job.slashkit, "slash-custom");
        assert_eq!(job.vivado, "vivado-custom");

        let parsed = args("Top.xo", "Top.xclbin");
        let error = plan_link(&parsed, Path::new("/work"), &state(Target::XilinxSlash))
            .expect_err("ZIP is required");
        assert!(error.to_string().contains(".zip"));

        let mut parsed = args("Top.xo", "Top.xclbin");
        parsed.sim = true;
        let error = plan_link(&parsed, Path::new("/work"), &state(Target::XilinxVitis))
            .expect_err("a PL-only XO has no simulation link");
        assert!(error.to_string().contains("with AI Engine tasks"));
    }

    /// The work state of a top on the AI Engine, which is all it runs.
    fn aie_top_state() -> WorkState {
        let input = |name| typed_port("istream", name, "int", 32);
        let mut sink = input("in");
        sink["frame"] = 16.into();
        let mut state = vitis_state(
            "Top",
            serde_json::json!({
                "Top": {"level": "upper", "synth": "aie", "ports": [input("src")],
                    "tasks": {"Sink": [{"args": {"in": arg("src", "istream")}}]}},
                "Sink": {"level": "lower", "synth": "aie", "srcs": ["Top.cpp"], "ports": [sink]}
            }),
        );
        state.flow.platform = Some("xilinx_vck190_base_202520_1".into());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state
    }

    #[test]
    fn a_top_on_the_ai_engine_links_its_zip_and_simulates_as_hw_emu() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut parsed = args("Top.zip", "Top.xclbin");
        parsed.package = dir.path().join("Top.zip");
        parsed.sim = true;
        let top = aie_top_state();
        let graph = (crate::aie::PACKAGE_LIBADF, b"graph\0\xff".as_slice());
        let arguments = (crate::aie::PACKAGE_ARGUMENTS, b"{}".as_slice());
        write_package(&parsed.package, &top, &[graph, arguments]);
        let plan = read_package_plan(&parsed, dir.path()).expect("plan");
        let LinkPlan::Aie(job) = plan else {
            panic!("expected an AI Engine link");
        };
        assert!(job.emulation);
        assert_eq!(job.platform, "xilinx_vck190_base_202520_1");
        assert_eq!(job.vivado_threads, 3);
        let libadf = dir.path().join("link/libadf.a");
        let metadata = dir.path().join("link/arguments.json");
        assert_eq!(job.libadf.as_std_path(), libadf);
        assert_eq!(job.arguments.as_std_path(), metadata);
        assert_eq!(fs_err::read(&libadf).unwrap(), graph.1);
        assert_eq!(fs_err::read(&metadata).unwrap(), arguments.1);

        write_package(&parsed.package, &top, &[(graph.0, b"replacement")]);
        let error = read_package_plan(&parsed, dir.path()).expect_err("incomplete package");
        assert!(error.to_string().contains(arguments.0), "{error}");
        assert_eq!(fs_err::read(&libadf).unwrap(), graph.1);

        let error = plan_link(&parsed, Path::new("/work"), &state(Target::XilinxVitis))
            .expect_err("a PL top packs an .xo");
        assert!(error.to_string().contains("link its `.xo`"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn graph_only_link_protects_the_zip_behind_a_package_symlink() {
        let top = aie_top_state();
        let graph = (crate::aie::PACKAGE_LIBADF, b"graph".as_slice());
        let arguments = (crate::aie::PACKAGE_ARGUMENTS, b"[]".as_slice());
        for file in [
            "Top.xclbin",
            "Top.xsa",
            "link/libadf.a",
            "link/arguments.json",
            "link/packaged.xclbin",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut parsed = args("Top.zip", "Top.xclbin");
            parsed.package = dir.path().join("Top.zip");
            parsed.output = dir.path().join("Top.xclbin");
            let source = dir.path().join(file);
            fs_err::create_dir_all(source.parent().unwrap()).unwrap();
            write_package(&source, &top, &[graph, arguments]);
            std::os::unix::fs::symlink(file, &parsed.package).unwrap();
            let before = fs_err::read(&parsed.package).unwrap();
            let plan = read_package_plan(&parsed, dir.path());
            if file.starts_with("link/") {
                let LinkPlan::Aie(job) = plan.expect("relocate the intermediate files") else {
                    panic!("expected an AI Engine link");
                };
                assert_ne!(job.work_dir.as_std_path(), dir.path().join("link"));
                assert_eq!(fs_err::read(job.libadf).unwrap(), graph.1);
                assert_eq!(fs_err::read(job.arguments).unwrap(), arguments.1);
            } else {
                let error = plan.expect_err("the final output would destroy the ZIP");
                assert!(error.to_string().contains(file), "{error}");
            }
            assert_eq!(fs_err::read(parsed.package).unwrap(), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn graph_only_link_preserves_files_supplied_for_pl() {
        let dir = tempfile::tempdir().unwrap();
        let mut parsed = args("Top.zip", "Top.xclbin");
        parsed.package = dir.path().join("Top.zip");
        parsed.output = dir.path().join("Top.xclbin");
        write_package(
            &parsed.package,
            &aie_top_state(),
            &[
                (crate::aie::PACKAGE_LIBADF, b"graph"),
                (crate::aie::PACKAGE_ARGUMENTS, b"[]"),
            ],
        );
        let config = dir.path().join("link/libadf.a");
        fs_err::create_dir_all(config.parent().unwrap()).unwrap();
        fs_err::write(&config, b"config").unwrap();
        parsed.connectivity = Some(config.clone());
        let xsa = parsed.output.with_extension("xsa");
        let xdc = dir.path().join("floorplan.xdc");
        std::os::unix::fs::symlink(&xsa, &xdc).unwrap();
        std::os::unix::fs::symlink("missing", &xsa).unwrap();
        parsed.floorplan_xdc = Some(xdc);
        let error =
            read_package_plan(&parsed, dir.path()).expect_err("XSA would remove an input link");
        assert!(error.to_string().contains("Top.xsa"), "{error}");
        assert_eq!(fs_err::read(&config).unwrap(), b"config");
        parsed.floorplan_xdc = None;
        let LinkPlan::Aie(job) = read_package_plan(&parsed, dir.path()).unwrap() else {
            panic!("expected an AI Engine link");
        };
        assert_eq!(fs_err::read(job.libadf).unwrap(), b"graph");
        assert_eq!(fs_err::read(config).unwrap(), b"config");
    }

    /// The result line carries the clock the bitstream records, the request,
    /// and the routed kernel timing whenever the link produced one.
    #[test]
    fn link_summary_reports_the_recorded_clock_and_routed_timing() {
        let output = LinkOutput {
            bitstream: "Top.xclbin".into(),
            requested_mhz: 300,
            recorded_mhz: 260.9,
            timing: Some(tapa_xilinx::RoutedTiming {
                kernel: tapa_xilinx::KernelTiming {
                    reported_target_period_ns: 3.333,
                    reported_target_mhz: 300.03,
                    wns_ns: -0.5,
                    achieved_period_ns: 3.833,
                    fmax_mhz: 260.9,
                },
                report: "timing_summary.rpt".into(),
            }),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(
            link_summary("Vitis", &output),
            "Vitis link produced Top.xclbin at 260.900000 MHz (requested 300 MHz); \
             routed kernel WNS -0.500 ns, Fmax 260.900 MHz"
        );
        let simulation = LinkOutput {
            recorded_mhz: 300.0,
            timing: None,
            ..output
        };
        assert_eq!(
            link_summary("SLASH", &simulation),
            "SLASH link produced Top.xclbin at 300.000000 MHz (requested 300 MHz)"
        );
    }

    fn write_package(package: &Path, state: &WorkState, entries: &[(&str, &[u8])]) {
        let state = crate::state::work::to_bytes(state).expect("state");
        let root = (crate::state::work::FILE_NAME, state.as_slice());
        let archive = zip_bytes(std::iter::once(root).chain(entries.iter().copied()));
        fs_err::write(package, archive).expect("write package");
    }

    #[cfg(unix)]
    #[test]
    fn the_linker_must_receive_the_package_that_supplied_the_target() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let mut parsed = args("Top.xo", "Top.xclbin");
        parsed.package = dir.path().join(std::ffi::OsStr::from_bytes(b"Top\xff.xo"));
        write_package(&parsed.package, &state(Target::XilinxVitis), &[]);
        let error = read_package_plan(&parsed, dir.path()).expect_err("unrepresentable XO");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    #[test]
    fn target_is_read_from_the_package_not_the_work_directory() {
        use tapa_ir::SynthTarget::{Aie, Hls};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut parsed = args("Top.xo", "Top.xclbin");
        parsed.package = dir.path().join("Top.xo");
        let mut state = state(Target::XilinxVitis);
        let mut array = typed_port("mmap", "data", "float*", 32);
        array["chan_count"] = 4.into();
        array["chan_size"] = 1024.into();
        // Only a crossing stream occupies a name in the packaged signature.
        state.graph = vitis_state(
            "Top",
            serde_json::json!({
                "Top": {"level": "upper", "ports": [
                    array, typed_port("async_mmap", "data_0", "int*", 32)
                ], "tasks": {
                    "A": [{"args": {"out": arg("data_0_tapa", "ostream")}}],
                    "B": [{"args": {"in": arg("data_0_tapa", "istream")}}]
                }, "fifos": {"data_0_tapa": crate::testutil::fifo(2, ("A", 0), ("B", 0))}},
                "A": {"level": "lower", "ports": [typed_port("ostream", "out", "int", 32)]},
                "B": {"level": "lower", "ports": [typed_port("istream", "in", "int", 32)]}
            }),
        )
        .graph;
        // The linking host has no local copy of this platform.
        for (versal, sink, alias) in [
            (false, Hls, "data_0_tapa"),
            (true, Hls, "data_0_tapa"),
            (true, Aie, "data_0_tapa_tapa"),
        ] {
            state.graph.tasks.get_mut("B").unwrap().synth = sink;
            state.flow.versal = Some(versal);
            write_package(&parsed.package, &state, &[]);
            let plan = read_package_plan(&parsed, dir.path()).expect("packaged flow");
            let LinkPlan::Vitis(job) = plan else {
                panic!("expected a Vitis link");
            };
            assert_eq!(job.versal, versal);
            assert_eq!(
                matches!(job.mode, VitisLinkMode::WithAie { .. }),
                sink == Aie
            );
            assert_eq!(job.memory_aliases["data_0"], alias);
        }
        parsed.connectivity = None;
        state.flow.skip_aie = true;
        write_package(&parsed.package, &state, &[]);
        let error = read_package_plan(&parsed, dir.path()).expect_err("hybrid only");
        assert!(error.to_string().contains("--skip-aie"), "{error}");
        state.flow.skip_aie = false;
        state.flow.versal = None;
        write_package(&parsed.package, &state, &[]);
        let error = read_package_plan(&parsed, dir.path()).expect_err("missing architecture");
        assert!(matches!(error, CliError::InvalidArg(message)
            if message.contains("flow.versal") && message.contains("tapa synth")
                && message.contains("tapa pack")));
        assert!(!dir.path().join("tapa.json").exists());
    }
}
