//! `tapa pack` orchestration.
//!
//! Resumes the synthesis checkpoint, projects the top task's external
//! ports into [`tapa_xilinx::PackageXoInputs`] and drives
//! [`tapa_xilinx::pack_xo`] against `<work_dir>/rtl` to produce the
//! `.xo`. One optional overlay is applied around the core pack:
//! `--custom-rtl <PATH>` (may repeat) validates user-supplied Verilog
//! files against the generated shells in `<work_dir>/template/` and copies them into
//! `<work_dir>/rtl` before Vivado runs; an active floorplan rejects
//! this late RTL mutation.
//!
//! The Vitis target emits an `.xo`, the SLASH target a `.zip` package,
//! and the HLS target a reproducible `.zip` archive. The bitstream
//! itself is produced by `tapa link` from the packaged artifact.

use std::path::{Path, PathBuf};

use clap::Parser;
use path_slash::PathExt;
use tapa_ir::Target;

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::json::pretty_bytes;
use crate::state::work::{self as work_io, WorkState};

mod cosim_metadata;
mod custom_rtl;
mod kernel_xml_ports;
pub(crate) mod vitis_packaging;

pub(crate) use cosim_metadata::{stamp_cosim_port_metadata, with_package_state};
use custom_rtl::Replacements;

#[derive(Debug, Parser)]
#[command(
    name = "pack",
    about = "Pack the generated RTL into an `.xo` or `.zip` package."
)]
pub struct PackArgs {
    /// Output `.xo` (Vitis target) or `.zip` (HLS and SLASH targets).
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Custom RTL files / folders (may repeat; unavailable after floorplan).
    #[arg(long, value_name = "PATH")]
    pub custom_rtl: Vec<PathBuf>,
}

impl PackArgs {
    /// Default to `work.<ext>` in the caller's current directory. Preserve
    /// existing suffixes when appending a missing package extension.
    fn output_path(&self, ext: &str) -> PathBuf {
        let mut path = self.output.clone().unwrap_or_else(|| PathBuf::from("work"));
        if path.extension().is_none_or(|suffix| suffix != ext) {
            path.as_mut_os_string().push(".");
            path.as_mut_os_string().push(ext);
        }
        path
    }
}

fn require_rtl(dir: &Path, target: Target) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let name = if target == Target::XilinxVitis {
        "RTL directory (run `tapa synth` first, or chain \
         `tapa analyze synth pack` in one invocation)"
    } else {
        "RTL directory (run `tapa synth` first)"
    };
    Err(CliError::MissingState {
        name: name.into(),
        path: dir.to_owned(),
    })
}

fn require_file(path: impl AsRef<Path>, name: &str) -> Result<()> {
    let path = path.as_ref();
    if path.is_file() {
        Ok(())
    } else {
        Err(CliError::MissingState {
            name: name.into(),
            path: path.to_owned(),
        })
    }
}

pub(super) fn require_extension(path: &Path, expected: &str, label: &str) -> Result<()> {
    if path.extension().and_then(std::ffi::OsStr::to_str) == Some(expected) {
        Ok(())
    } else {
        Err(CliError::InvalidArg(format!(
            "{label} `{}` must use the `.{expected}` extension",
            path.display()
        )))
    }
}

/// Package a previously synthesized work directory.
pub fn run(args: &PackArgs, ctx: &CliContext) -> Result<()> {
    run_from(args, ctx, None)
}

/// Check and package the same synthesis snapshot for every target.
pub(crate) fn run_from(
    args: &PackArgs,
    ctx: &CliContext,
    previous: Option<WorkState>,
) -> Result<()> {
    let state = work_io::resume(&ctx.work_dir, previous)?;
    if !state.flow.synthed {
        return Err(CliError::MissingState {
            name: "completed synthesis (run `tapa synth` first)".into(),
            path: work_io::path_in(&ctx.work_dir),
        });
    }
    if state.floorplan.is_some() {
        // An overlay could change the cell names the placement constrains.
        if !args.custom_rtl.is_empty() {
            return Err(CliError::InvalidArg(
                "`--custom-rtl` cannot modify RTL after floorplanning; omit it or rerun \
                 synthesis and packaging without the active floorplan"
                    .into(),
            ));
        }
        let path = ctx.work_dir.join(crate::steps::floorplan::FLOORPLAN_XDC);
        require_file(
            &path,
            "published floorplan constraints (rerun `tapa floorplan`)",
        )?;
    }
    match state.graph.target {
        Target::XilinxVitis | Target::XilinxSlash => vitis_packaging::pack(args, ctx, state),
        Target::XilinxHls => pack_hls_zip(args, ctx, state),
    }
}

fn archive_name(dir: &Path, prefix: &str, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(dir).map_err(|_| {
        CliError::Archive(format!(
            "file `{}` is not under the directory `{}`",
            path.display(),
            dir.display()
        ))
    })?;
    Ok(format!("{prefix}/{}", rel.to_slash_lossy()))
}

/// Keep each task's reports in a distinct archive directory.
pub(super) fn collect_hls_reports(
    work_dir: &Path,
    keep: impl Fn(&Path) -> bool,
) -> Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    let root = work_dir.join("hls");
    if !root.is_dir() {
        return Ok(files);
    }
    for task in fs_err::read_dir(root)? {
        let task = task?;
        let report = task.path().join("report");
        if !task.file_type()?.is_dir() || !report.is_dir() {
            continue;
        }
        let prefix = format!("report/{}", task.file_name().to_string_lossy());
        for path in crate::util::regular_files(&report, |_| true) {
            let path = path?;
            if keep(&path) {
                let name = archive_name(&report, &prefix, &path)?;
                files.push((path, name));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn add_zip_entry(z: &mut PackageZip, name: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    z.start_file(name, opts)
        .map_err(|e| CliError::Archive(format!("cannot start zip entry `{name}`: {e}")))?;
    z.write_all(bytes)?;
    Ok(())
}

fn add_state_entry(z: &mut PackageZip, state: &impl serde::Serialize) -> Result<()> {
    add_zip_entry(z, work_io::FILE_NAME, &pretty_bytes(state)?)
}

/// SLASH requires the synthesis report. HLS includes it when available.
fn add_synthesis_report(z: &mut PackageZip, report: &Path) -> Result<()> {
    add_zip_entry(z, "report.yaml", &fs_err::read(report)?)
}

type PackageZip = zip::ZipWriter<std::io::BufWriter<fs_err::File>>;

/// Publish the ZIP only after every entry and its central directory are on disk.
fn write_zip(
    path: &Path,
    add_entries: impl FnOnce(&mut PackageZip, &Path) -> Result<()>,
) -> Result<()> {
    use std::io::Write as _;

    tapa_xilinx::publish_zip(path, CliError::InvalidArg, |staged, destination| {
        let file = fs_err::File::create(staged)?;
        let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
        add_entries(&mut zip, destination)?;
        zip.finish()
            .map_err(|e| CliError::Archive(format!("cannot finalize the archive: {e}")))?
            .flush()?;
        Ok(())
    })
}

/// Every file under `dir`, sorted by path, added under the archive's
/// `<prefix>/` tree.
fn add_dir_to_zip(z: &mut PackageZip, dir: &Path, prefix: &str, destination: &Path) -> Result<()> {
    let mut files = crate::util::regular_files(dir, |entry| {
        if entry.file_type().is_dir() {
            let name = entry.file_name().to_string_lossy();
            return !tapa_xilinx::is_zip_staging_dir(&name);
        }
        entry.path() != destination
    })
    .collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    for path in files {
        let name = archive_name(dir, prefix, &path)?;
        add_zip_entry(z, &name, &fs_err::read(path)?)?;
    }
    Ok(())
}

/// A saved plan uses flattened PL invocation names, even in mixed designs.
fn check_routes(design: &tapa_ir::Graph, plan: Option<&tapa_ir::FloorplanResult>) -> Result<()> {
    let Some(plan) = plan else {
        return Ok(());
    };
    // A published RTL package need not have a flattenable source graph.
    // Check all path shapes even when task endpoints cannot be inferred.
    let known = design.tasks[&design.top].level != tapa_ir::TaskLevel::Lower
        && (!plan.regions.is_empty() || !plan.routes.is_empty());
    let projection = if known {
        tapa_ir::transforms::flatten_with_origins(design)
            .inspect_err(|error| log::debug!("cannot check saved placements: {error}"))
            .ok()
    } else {
        None
    };
    match projection {
        Some(ref flat) => plan.routed_projection(flat),
        None => plan.routed(None),
    }
    .map_err(CliError::Floorplan)?;
    Ok(())
}

/// Bundle the RTL tree, cosim inputs and timestamp-redacted HLS reports.
fn pack_hls_zip(args: &PackArgs, ctx: &CliContext, state: WorkState) -> Result<()> {
    let work_dir = ctx.work_dir.as_path();
    let rtl_dir = work_dir.join("rtl");
    check_routes(&state.graph, state.floorplan.as_ref())?;
    require_rtl(&rtl_dir, state.graph.target)?;
    let staged = Replacements::stage(work_dir, &rtl_dir, &state.graph, Some(&args.custom_rtl))?;
    let output_path = args.output_path("zip");
    let rtl_dir = fs_err::canonicalize(&rtl_dir)?;
    staged.pack(|| {
        write_zip(&output_path, |z, destination| {
            add_dir_to_zip(z, &rtl_dir, "rtl", destination)?;
            let report = work_dir.join("report.yaml");
            if report.is_file() {
                add_synthesis_report(z, &report)?;
            }
            add_state_entry(z, &stamp_cosim_port_metadata(state))?;

            for (rpt, name) in collect_hls_reports(work_dir, |path| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with("_csynth.rpt"))
            })? {
                // Preserve non-UTF-8 reports verbatim.
                let bytes = match String::from_utf8(fs_err::read(rpt)?) {
                    Ok(text) => tapa_xilinx::normalize_hls_report_text(&text).into_bytes(),
                    Err(error) => error.into_bytes(),
                };
                add_zip_entry(z, &name, &bytes)?;
            }
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::similar_names,
        reason = "the `args`/`argv` pair appears throughout the dispatcher; \
                  matching the production names keeps tests legible"
    )]

    use super::*;
    use crate::testutil::{ctx_at, port, state_with_top, top_task};
    use std::path::Path;
    use tapa_ir::{Area, ArgCategory, ClockPeriod, TaskLevel};

    fn parse_pack(extra: &[&str]) -> PackArgs {
        let mut argv = vec!["pack"];
        argv.extend_from_slice(extra);
        PackArgs::try_parse_from(argv).expect("parse pack args")
    }

    fn write_state(work_dir: &Path, target: Target) -> WorkState {
        fs_err::create_dir_all(work_dir).expect("mkdir work");
        let mut top = top_task(TaskLevel::Upper);
        top.ports = vec![
            port("gmem0", ArgCategory::Mmap, "int*", 512),
            port("s_in", ArgCategory::Istream, "int", 32),
        ];
        top.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        top.self_area = Some(Area::default());
        top.total_area = Some(Area {
            lut: 1,
            ..Area::default()
        });
        let mut state = state_with_top(target, top);
        state.flow.part_num = Some("xcu250-figd2104-2L-e".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state.flow.synthed = true;
        work_io::store(work_dir, &state).expect("store state");
        state
    }

    #[test]
    fn package_output_appends_only_a_missing_suffix() {
        for ext in ["xo", "zip"] {
            let path = |name: &str| parse_pack(&["-o", name]).output_path(ext);
            let expected = |stem: &str| PathBuf::from(format!("{stem}.{ext}"));
            assert_eq!(parse_pack(&[]).output_path(ext), expected("work"));
            assert_eq!(path("artifact"), expected("artifact"));
            assert_eq!(path(&format!("ok.{ext}")), expected("ok"));
            assert_eq!(path("dir/top.rtl"), expected("dir/top.rtl"));
            assert_eq!(path("top."), expected("top."));
        }
    }

    #[test]
    fn unsupported_target_is_rejected_with_the_supported_flows() {
        // State parsing rejects an unsupported flow and lists the valid ones.
        let dir = tempfile::tempdir().expect("tempdir");
        write_state(dir.path(), Target::XilinxHls);
        let path = crate::state::work::path_in(dir.path());
        let text = fs_err::read_to_string(&path).expect("read state");
        fs_err::write(&path, text.replace("xilinx-hls", "cpu-sim")).expect("write state");

        let ctx = ctx_at(dir.path());
        let err = run(&parse_pack(&[]), &ctx).expect_err("unknown target must reject");
        let text = err.to_string();
        assert!(
            text.contains("cpu-sim") && text.contains("xilinx-vitis"),
            "error must name the bad target and the supported flows; got {text}",
        );
    }

    #[test]
    fn xilinx_hls_target_produces_zip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let published = write_state(dir.path(), Target::XilinxHls);
        let checkpoint = work_io::to_bytes(&published).expect("serialize checkpoint");
        let mut expected = published.clone();

        // Minimal synthesis artifacts: one RTL file + a csynth report
        // whose `Date:` line should be normalized by the redactor.
        let rtl_dir = dir.path().join("rtl");
        fs_err::create_dir_all(&rtl_dir).expect("mkdir rtl");
        fs_err::write(rtl_dir.join("Top.v"), b"module Top; endmodule\n").expect("write rtl stub");
        let report_dir = dir.path().join("hls/Top/report");
        fs_err::create_dir_all(&report_dir).expect("mkdir hls report");
        fs_err::write(
            report_dir.join("Top_csynth.rpt"),
            b"== Header\nDate:           Mon Jan 02 03:04:05 2024\n== End\n",
        )
        .expect("write csynth stub");
        // Kept HLS projects may contain another copy of the report. It must
        // not leak into the public archive alongside the curated report.
        let project_report_dir = dir.path().join("hls/Top/project/Top/syn/report");
        fs_err::create_dir_all(&project_report_dir).expect("mkdir project report");
        fs_err::write(
            project_report_dir.join("Top_csynth.rpt"),
            b"project-internal duplicate\n",
        )
        .expect("write project report stub");

        let output_path = rtl_dir.join("work.zip");
        let output_str = output_path.to_str().expect("utf-8 output");
        let ctx = ctx_at(dir.path());
        let args = parse_pack(&["--output", output_str]);
        run(&args, &ctx).expect("xilinx-hls pack must succeed");
        assert!(output_path.exists(), "expected {output_str} to be written");

        let zip_bytes = fs_err::read(&output_path).expect("read zip");
        run_from(&args, &ctx, Some(published)).expect("repack nested output");
        assert_eq!(fs_err::read(&output_path).unwrap(), zip_bytes);
        let mut zr = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).expect("open zip");
        let names: Vec<String> = (0..zr.len())
            .map(|i| zr.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert_eq!(
            names.iter().filter(|name| name.starts_with("rtl/")).count(),
            1,
            "only the RTL input belongs in the archive: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "tapa.json"),
            "tapa.json missing: {names:?}"
        );

        // Keep the entire state except for the missing measurement and
        // the two cosimulation port defaults. The runtime parses these bytes.
        let top = expected.graph.tasks.get_mut("Top").unwrap();
        top.ports[0].mmap_addr_width = Some(64);
        top.ports[1].stream_depth = Some(16);
        let mut read_entry =
            |name: &str| std::io::read_to_string(zr.by_name(name).unwrap()).unwrap();
        let json = read_entry("tapa.json");
        assert_eq!(json.as_bytes(), work_io::to_bytes(&expected).unwrap());
        assert_eq!(WorkState::from_json(&json).unwrap(), expected);
        assert_eq!(
            fs_err::read(work_io::path_in(dir.path())).unwrap(),
            checkpoint,
            "pack must leave the raw areas and unstamped ports in the work directory",
        );
        assert!(names.iter().any(|n| n == "rtl/Top.v"));
        assert!(names.iter().any(|n| n == "report/Top/Top_csynth.rpt"));
        assert_eq!(
            names
                .iter()
                .filter(|n| n.ends_with("/Top_csynth.rpt"))
                .count(),
            1,
            "kept HLS project reports must not be duplicated: {names:?}"
        );
        // AC-2: ZIP entry names must never contain platform separators.
        for name in &names {
            assert!(
                !name.contains('\\'),
                "ZIP entry name must use forward slashes: {name}"
            );
        }

        let rpt = read_entry("report/Top/Top_csynth.rpt");
        assert!(
            rpt.contains("Date:           Tue Jan 01 00:00:00 1980"),
            "csynth Date not redacted: {rpt}"
        );
    }

    #[test]
    fn missing_rtl_dir_surfaces_missing_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_state(dir.path(), Target::XilinxVitis);
        let ctx = ctx_at(dir.path());
        let err = run(&parse_pack(&[]), &ctx).expect_err("missing rtl dir must fail");
        assert!(matches!(err, CliError::MissingState { ref name, .. } if name.contains("RTL")));
    }

    #[test]
    fn incomplete_synthesis_is_rejected_before_packaging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = write_state(dir.path(), Target::XilinxVitis);
        state.flow.synthed = false;
        work_io::store(dir.path(), &state).expect("store");

        let args = parse_pack(&[]);
        let error = run(&args, &ctx_at(dir.path()))
            .expect_err("pack must not consume partial synthesis outputs");
        assert!(
            matches!(error, CliError::MissingState { ref name, ref path }
                if name == "completed synthesis (run `tapa synth` first)"
                    && path == &work_io::path_in(dir.path())),
            "got {error}",
        );
    }

    #[test]
    fn saved_controls_follow_the_leaf_inside_a_detached_scope_without_streams() {
        let check = |step: i64, plan: &tapa_ir::FloorplanResult| {
            let state = crate::testutil::vitis_state(
                "Top",
                serde_json::json!({
                    "Top": {"level": "upper", "tasks": {"Scope": [{"args": {}, "step": -1}]}},
                    "Scope": {"level": "upper", "tasks": {"Leaf": [
                        {"args": {}, "step": step}, {"args": {}, "step": -1}
                    ]}},
                    "Leaf": {"level": "lower"}
                }),
            );
            check_routes(&state.graph, Some(plan))
        };
        let mut plan = crate::testutil::control_floorplan(
            [(0, 0), (1, 0)],
            tapa_ir::PipelineScheme::Single,
            &[("Leaf_0", true)],
        );
        check(0, &plan).unwrap();
        assert!(matches!(check(-1, &plan), Err(CliError::Floorplan(message))
            if message.contains("Leaf_0") && message.contains("must not have a Completion")));
        // The paths narrow the global placement to the first slot.
        let wide = tapa_ir::Coor::span(0, 0, 1, 0);
        plan.regions
            .insert(tapa_ir::global_controller_instance_name().into(), wide);
        for name in [
            tapa_ir::scope_controller_instance_name("Scope_0_Top"),
            tapa_ir::local_controller_instance_name("Scope_0_Top"),
        ] {
            plan.regions.insert(name.clone(), tapa_ir::Coor::slot(1, 0));
            assert!(matches!(check(0, &plan), Err(CliError::Floorplan(message))
                if message.contains(&name) && message.contains("global controller")));
            plan.regions.insert(name, tapa_ir::Coor::slot(0, 0));
            check(0, &plan).unwrap();
        }
        // With no route the controllers need a common slot. The scope
        // controllers require the first and the leaf's local one the second.
        let mut unrouted = plan.clone();
        unrouted.routes.clear();
        unrouted.regions.insert("Leaf_0".into(), wide);
        assert!(
            matches!(check(0, &unrouted), Err(CliError::Floorplan(message))
            if message.contains("Leaf_0") && message.contains("missing its Launch"))
        );
        // Without scope constraints either leaf fits the global region
        // alone. With no crossing, both have to fit the same slot.
        unrouted
            .regions
            .retain(|name, _| !name.contains("Scope_0_Top"));
        check(0, &unrouted).unwrap();
        unrouted
            .regions
            .insert("Leaf_1".into(), tapa_ir::Coor::slot(0, 0));
        assert!(
            matches!(check(0, &unrouted), Err(CliError::Floorplan(message))
            if message.contains("Leaf_1") && message.contains("missing its Launch"))
        );
        let completion = plan.routes.pop().unwrap();
        plan.routes.reverse();
        check(-1, &plan).unwrap();
        assert!(matches!(check(0, &plan), Err(CliError::Floorplan(message))
            if message.contains("Leaf_0") && message.contains("missing its Completion")));
        plan.regions.remove("Leaf_0");
        check(0, &plan).unwrap();
        let local = tapa_ir::local_controller_instance_name("Leaf_0");
        plan.regions
            .insert(local.clone(), tapa_ir::Coor::slot(0, 0));
        assert!(matches!(check(0, &plan), Err(CliError::Floorplan(message))
            if message.contains(&local)));

        // Removing placements cannot change who sends completion or
        // allow a reply to originate from a different physical child.
        plan.regions.clear();
        plan.routes.push(completion);
        check(0, &plan).unwrap();
        assert!(matches!(check(-1, &plan), Err(CliError::Floorplan(message))
            if message.contains("Leaf_0") && message.contains("must not have a Completion")));
        plan.grid = (2, 2);
        plan.routes.last_mut().unwrap().route[0] = (1, 1);
        assert!(matches!(check(0, &plan), Err(CliError::Floorplan(message))
            if message.contains("Leaf_0") && message.contains("conflicts with child placement")));
    }

    #[test]
    fn every_target_checks_the_published_floorplan_before_packaging() {
        use tapa_ir::{
            AxiChannel, AxiEndpoint, Coor, MemoryBank, PipelineRoute, PipelineScheme, RoutedChannel,
        };

        for target in [Target::XilinxVitis, Target::XilinxHls, Target::XilinxSlash] {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path();
            let mut state = write_state(work, target);
            // An opaque top still has to honor the saved physical endpoints.
            state.graph.tasks.get_mut("Top").unwrap().level = TaskLevel::Lower;
            let mut plan = crate::testutil::mock_floorplan_result("u280", (2, 3));
            plan.regions.insert("reader".into(), Coor::slot(0, 1));
            // Read data must travel from the bank to the reader.
            plan.routes.push(PipelineRoute {
                channel: RoutedChannel::Axi {
                    endpoint: AxiEndpoint {
                        instance: "reader".into(),
                        port: "data".into(),
                        top_port: "mem".into(),
                    },
                    bank: MemoryBank::Hbm { index: 0 },
                    channel: AxiChannel::ReadData,
                },
                route: vec![(0, 1), (0, 0)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![],
            });
            state.floorplan = Some(plan);
            work_io::store(work, &state).unwrap();
            let pack = |args: &[&str]| run(&parse_pack(args), &ctx_at(work)).unwrap_err();
            assert!(matches!(pack(&[]), CliError::MissingState { name, .. }
                if name.contains("floorplan constraints")));

            fs_err::write(
                work.join(crate::steps::floorplan::FLOORPLAN_XDC),
                "constraints",
            )
            .unwrap();
            assert!(
                matches!(pack(&["--custom-rtl", "replacement.v"]), CliError::InvalidArg(message)
                if message.contains("--custom-rtl") && message.contains("after floorplanning"))
            );
            assert!(matches!(pack(&[]), CliError::Floorplan(message)
                if message.contains("reader") && message.contains("ReadData")
                    && message.contains("must end at child slot")));
            // With a known hierarchy, a well-oriented route still needs an owner.
            state.graph.tasks.get_mut("Top").unwrap().level = TaskLevel::Upper;
            let plan = state.floorplan.as_mut().unwrap();
            let route = &mut plan.routes[0];
            route.route.reverse();
            let bus = route.channel.clone();
            for channel in [
                bus.clone(),
                RoutedChannel::Stream {
                    fifo: "s_in".into(),
                },
                RoutedChannel::Control {
                    instance: "reader".into(),
                    channel: tapa_ir::ControlChannel::Launch,
                },
            ] {
                plan.routes[0].channel = channel;
                assert!(matches!(check_routes(&state.graph, Some(plan)),
                    Err(CliError::Floorplan(message)) if message.contains("unknown")));
            }
            let route = &mut plan.routes[0];
            route.channel = bus;
            // A Body on the wrong slot is invalid independently of the endpoint.
            route.reg_regions.push((1, 1));
            work_io::store(work, &state).unwrap();
            assert!(matches!(pack(&[]), CliError::Floorplan(message)
                if message.contains("ReadData") && message.contains("SLOT_X1Y1")));
            // A matching Body and path still have to fit the recorded grid.
            let route = &mut state.floorplan.as_mut().unwrap().routes[0];
            route.reg_regions[0] = (2, 1);
            route.route.insert(1, route.reg_regions[0]);
            work_io::store(work, &state).unwrap();
            assert!(matches!(pack(&[]), CliError::Floorplan(message)
                if message.contains("SLOT_X2Y1") && message.contains("2x3")));
        }
    }
}
