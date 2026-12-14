//! Per-task out-of-context Vivado synth and hierarchical utilization
//! parsing.
//!
//! Given the work directory layout produced by `generate_rtl_tree`
//! (`<work_dir>/rtl/*.v`) and the per-task sources staged by
//! `stage_hls_sources` (the rewritten tree's ownership manifest), for
//! each unique child task of the top task this module:
//!
//!   1. Reuses `<work_dir>/report/<task>.hier.util.rpt` only when it is
//!      at least as new as every one of the rewritten tree's freshness
//!      dependencies and the `.settings` recorded beside it still match:
//!      the Vivado script (part and top module) and a digest of the RTL
//!      tree it reads, plus the digest of the report Vivado wrote.
//!   2. Otherwise builds an out-of-context `synth_design` TCL, drives
//!      it through [`run_vivado`], requires that the `.rpt` now exists
//!      and is strictly newer than it was before.
//!   3. Parses the hierarchical utilization `.rpt` via
//!      [`parse_utilization_rpt`]. A successful parse certifies the cache
//!      and supplies the task's `total_area` (`Option<tapa_ir::Area>`):
//!      `BRAM_18K = RAMB36*2 + RAMB18`, `DSP = "DSP Blocks"`,
//!      `FF = FFs`, `LUT = "Total LUTs"`, `URAM = URAM`.
//!
//! Independent Vivado runs honor the requested `jobs` limit; parsed
//! results are folded into the design in task order.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tapa_ir::{Area, Design};
use tapa_xilinx::{parse_utilization_rpt, run_vivado, ToolRunner, UtilizationReport, VivadoJob};

use crate::error::{CliError, Result};

use super::hls_sources::{optional_mtime, TaskSources};
use super::resolve_worker_count;

/// Render the out-of-context Vivado utilization script for one module.
fn build_report_util_tcl(module_name: &str, part_num: &str) -> String {
    #[derive(askama::Template)]
    #[template(path = "report_util.tcl.j2", escape = "none")]
    struct Template<'a> {
        part_num: &'a str,
        module_name: &'a str,
    }
    askama::Template::render(&Template {
        part_num,
        module_name,
    })
    .expect("render succeeds")
}

/// Drive per-task out-of-context Vivado synthesis against
/// `<work_dir>/rtl` and fold each hierarchical utilization result into
/// the corresponding task's `total_area`.
pub(super) fn emit_post_synth_util(
    work_dir: &Path,
    design: &mut Design,
    part_num: &str,
    jobs: Option<u32>,
    runner: &dyn ToolRunner,
    sources: &TaskSources,
    emission: Option<&Design>,
) -> Result<()> {
    let rtl_dir = work_dir.join("rtl");
    let report_dir = work_dir.join("report");
    fs::create_dir_all(&report_dir)?;

    let modules = top_task_child_names(emission.unwrap_or(design));
    if modules.is_empty() {
        return Ok(());
    }
    let rtl_digest = rtl_tree_digest(&rtl_dir)?;
    let workers = resolve_worker_count(jobs, modules.len());
    let results = crate::util::run_ordered(
        modules,
        workers,
        "post-synth utilization",
        CliError::Codegen,
        |name| {
            measure_module(
                runner,
                work_dir,
                &rtl_dir,
                &rtl_digest,
                &name,
                part_num,
                sources,
            )
            .map(|area| (name, area))
        },
    )?;
    // The requested top owns the measurement. Vivado may print the RTL
    // declaration's spelling instead, e.g. an escaped identifier or alias.
    for result in results {
        let (name, area) = result?;
        if let Some(task) = design.tasks.get_mut(&name) {
            task.total_area = Some(area);
        }
    }
    Ok(())
}

fn measure_module(
    runner: &dyn ToolRunner,
    work_dir: &Path,
    rtl_dir: &Path,
    rtl_digest: &str,
    module_name: &str,
    part_num: &str,
    sources: &TaskSources,
) -> Result<Area> {
    let rpt_path = post_syn_rpt_path(work_dir, module_name);
    let settings_path = rpt_path.with_extension("settings");
    let prev_mtime = optional_mtime(&rpt_path);
    let tcl = build_report_util_tcl(module_name, part_num);
    let settings = report_settings(rtl_digest, &tcl);
    let reusable = fs::read_to_string(&settings_path).ok().filter(|saved| {
        saved.starts_with(&settings)
            && prev_mtime.is_some_and(|report| sources.dependencies_match(|dep| dep <= report))
    });

    // Parse and fingerprint the same bytes. A different valid report is a
    // cache miss even if its timestamp and displayed top both look right.
    let read = || -> Result<_> {
        let text = fs::read_to_string(&rpt_path)?;
        let report = parse_utilization_rpt(&text)?;
        let stamp = format!("{settings}{}\n", hex(&Sha256::digest(text)));
        Ok((stamp, report))
    };
    if let Some(saved) = reusable {
        let result = read();
        if result.is_err() {
            fs::remove_file(&settings_path)?;
        }
        let (stamp, report) = result?;
        // Before report digests, only the literal top identified the task.
        if saved == stamp || (saved == settings && report.instance == module_name) {
            return Ok(total_area(&report));
        }
    }
    super::refresh_cache(&settings_path, || {
        run_one(runner, rtl_dir, &rpt_path, tcl)?;
        // A missing report sorts before any timestamp, including on a first run.
        if optional_mtime(&rpt_path) <= prev_mtime {
            return Err(CliError::Codegen(format!(
                "post-synth util: Vivado returned success but the \
                 utilization report for `{module_name}` was not \
                 (re)written at {}",
                rpt_path.display(),
            )));
        }
        let (stamp, report) = read()?;
        Ok((stamp, total_area(&report)))
    })
}

/// Child-task names of the top task — the unique set of
/// instantiated task names directly under `design.top`.
///
/// Uses `BTreeMap` (alphabetical) order so iteration is deterministic.
fn top_task_child_names(design: &Design) -> Vec<String> {
    design
        .tasks
        .get(&design.top)
        .map(|t| t.tasks.keys().cloned().collect())
        .unwrap_or_default()
}

/// Return `<work_dir>/report/<module>.hier.util.rpt`.
fn post_syn_rpt_path(work_dir: &Path, module_name: &str) -> PathBuf {
    work_dir
        .join("report")
        .join(format!("{module_name}.hier.util.rpt"))
}

/// What a utilization report was computed from: the Vivado script, which
/// names the part and the top module, and the RTL tree it reads.
fn report_settings(rtl_digest: &str, tcl: &str) -> String {
    format!("tapa-util-cache-v1\n{tcl}\n{rtl_digest}\n")
}

/// A digest of every file under the RTL tree the utilization script reads
/// (`*.v`, `*.tcl`, and IP `*.xci`), by relative path and content.
fn rtl_tree_digest(rtl_dir: &Path) -> Result<String> {
    let mut files =
        crate::util::regular_files(rtl_dir, |_| true).collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    let mut hasher = Sha256::new();
    for file in &files {
        let relative = file.strip_prefix(rtl_dir).unwrap_or(file);
        let bytes = fs::read(file)?;
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(digest: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(2 * digest.len());
    for byte in digest {
        write!(hex, "{byte:02x}").expect("write String");
    }
    hex
}

fn run_one(runner: &dyn ToolRunner, rtl_dir: &Path, rpt_path: &Path, tcl: String) -> Result<()> {
    // `rpt_path` sits under the work dir, which `CliContext` absolutizes
    // at construction (tests pass absolute tempdirs), so it is already
    // absolute and its parent always exists.
    fs::create_dir_all(rpt_path.parent().expect("report path has a parent"))?;
    let abs_hdl =
        crate::util::utf8(fs::canonicalize(rtl_dir).unwrap_or_else(|_| rtl_dir.to_path_buf()));
    let abs_rpt = crate::util::utf8(rpt_path);

    let mut job = VivadoJob::new(tcl);
    job.tclargs = vec![
        tapa_xilinx::ToolValue::path(&abs_hdl),
        tapa_xilinx::ToolValue::path(&abs_rpt),
    ];
    job.uploads = vec![abs_hdl];
    job.downloads = vec![abs_rpt
        .parent()
        .expect("report path has a parent")
        .to_path_buf()];
    run_vivado(runner, &job)?;
    Ok(())
}

/// Vivado reports BRAM in two sizes. Keep signed arithmetic through
/// the conversion to 18K blocks. Missing or non-integer cells count as zero.
fn total_area(util: &UtilizationReport) -> Area {
    let metric = |key: &str| {
        util.metrics
            .get(key)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };
    Area {
        lut: metric("Total LUTs").unsigned_abs(),
        ff: metric("FFs").unsigned_abs(),
        bram_18k: metric("RAMB36")
            .saturating_mul(2)
            .saturating_add(metric("RAMB18"))
            .unsigned_abs(),
        dsp: metric("DSP Blocks").unsigned_abs(),
        uram: metric("URAM").unsigned_abs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use tapa_xilinx::{MockToolRunner, ToolInvocation, ToolOutput, XilinxError};

    use crate::steps::synth::fixtures;

    fn sample_rpt(instance: &str) -> String {
        format!(
            "Hierarchical Utilization Report\n\
             | Device : xcu250\n\
             +------+-------+-------+-------------+-----+------+------+\n\
             | Instance | Total LUTs | FFs | DSP Blocks | URAM | RAMB36 | RAMB18 |\n\
             +------+-------+-------+-------------+-----+------+------+\n\
             | {instance} | 100 | 200 | 3 | 1 | 4 | 5 |\n\
             +------+-------+-------+-------------+-----+------+------+\n"
        )
    }

    fn two_child_design() -> Design {
        let mut design = fixtures::vadd_design();
        let mut mul = design.tasks["Add"].clone();
        mul.srcs = vec!["Mul.cpp".to_string()];
        design.tasks.insert("Mul".to_string(), mul);
        design
            .tasks
            .get_mut("VecAdd")
            .expect("VecAdd present")
            .tasks
            .insert("Mul".to_string(), fixtures::instances(1));
        design
    }

    struct ConcurrentVivadoRunner {
        expected: usize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        entered: Mutex<usize>,
        entered_cv: Condvar,
    }

    impl ConcurrentVivadoRunner {
        fn new(expected: usize) -> Self {
            Self {
                expected,
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                entered: Mutex::new(0),
                entered_cv: Condvar::new(),
            }
        }
    }

    impl ToolRunner for ConcurrentVivadoRunner {
        fn run(&self, inv: &ToolInvocation) -> tapa_xilinx::Result<ToolOutput> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            {
                let mut entered = self.entered.lock().unwrap();
                *entered += 1;
                self.entered_cv.notify_all();
                while *entered < self.expected {
                    let (next, timeout) = self
                        .entered_cv
                        .wait_timeout(entered, Duration::from_secs(1))
                        .unwrap();
                    entered = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }

            let args = inv.local_args();
            let rpt_path = args.last().ok_or_else(|| XilinxError::ToolFailure {
                program: inv.program.clone(),
                code: -1,
                stderr: "missing report path argument".to_string(),
            })?;
            let instance = Path::new(rpt_path)
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.split('.').next())
                .ok_or_else(|| XilinxError::ToolFailure {
                    program: inv.program.clone(),
                    code: -1,
                    stderr: format!("invalid report path: {rpt_path}"),
                })?;
            fs::write(rpt_path, sample_rpt(instance))?;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolOutput::default())
        }
    }

    /// The report and settings an earlier successful run for `part` left.
    fn seed_report(work: &Path, module: &str, part: &str) {
        let rpt_path = post_syn_rpt_path(work, module);
        fs::create_dir_all(rpt_path.parent().expect("report dir")).expect("mkdir report");
        fs::write(&rpt_path, sample_rpt(module)).expect("seed rpt");
        let digest = rtl_tree_digest(&work.join("rtl")).expect("digest");
        fs::write(
            rpt_path.with_extension("settings"),
            report_settings(&digest, &build_report_util_tcl(module, part)),
        )
        .expect("seed settings");
    }

    /// A report newer than every source still describes other RTL once
    /// synthesis targets another part or regenerates different RTL (a new
    /// clock or HLS configuration), so both must rerun Vivado.
    #[test]
    fn post_synth_util_reruns_a_report_for_another_part_or_rtl() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path();
        setup_work_dir(work, &["Add", "VecAdd"]);
        fs::write(work.join("rtl/Add.v"), "module Add(); endmodule\n").expect("rtl");
        seed_report(work, "Add", "xcu55c-fsvh2892-2L-e");
        let rpt_path = crate::util::utf8(post_syn_rpt_path(work, "Add"));
        let design = fixtures::vadd_design();
        let sources = fixtures::staged(work, &design);
        let run = |part: &str| {
            let runner = MockToolRunner::new();
            runner.push_ok("vivado", ToolOutput::default());
            // Vivado can spell the top like its RTL declaration, even when
            // the selected top is a case alias. The Add job owns its report.
            runner.attach_download(rpt_path.clone(), sample_rpt("ADD").into_bytes());
            fixtures::age_cache(work, &rpt_path);
            let mut measured = design.clone();
            emit_post_synth_util(work, &mut measured, part, None, &runner, &sources, None)
                .expect("post-synth utilization");
            assert_eq!(measured.tasks["Add"].total_area.unwrap().lut, 100);
            runner.calls().len()
        };

        assert_eq!(run("xcvu9p-flgb2104-2-i"), 1, "another part must rerun");
        assert_eq!(run("xcvu9p-flgb2104-2-i"), 0, "the same part and RTL reuse");
        fs::write(work.join("rtl/Add.v"), "module Add(); wire w; endmodule\n").expect("rtl");
        assert_eq!(run("xcvu9p-flgb2104-2-i"), 1, "changed RTL must rerun");

        let part = "xcvu9p-flgb2104-2-i";
        fs::write(&rpt_path, sample_rpt("ADD").replace("100", "900")).unwrap();
        assert_eq!(
            run(part),
            1,
            "a different report for the same top must rerun"
        );
        seed_report(work, "Add", part);
        fs::write(&rpt_path, sample_rpt("Mul")).unwrap();
        assert_eq!(run(part), 1, "a legacy report from another task must rerun");
    }

    fn setup_work_dir(dir: &Path, tasks: &[&str]) {
        fs::create_dir_all(dir.join(crate::tapacc::REWRITTEN_DIR)).expect("mkdir rewritten");
        fs::create_dir_all(dir.join("rtl")).expect("mkdir rtl");
        let mut owned = Vec::new();
        for name in tasks {
            let src = format!("{name}.cpp");
            let body = format!("void {name}() {{}}\n");
            fs::write(dir.join(crate::tapacc::REWRITTEN_DIR).join(&src), body).expect("write src");
            owned.push(src);
        }
        let owned = owned.iter().map(String::as_str).collect::<Vec<_>>();
        fixtures::write_manifest(dir, &owned);
    }

    /// A fresh malformed report must not keep the next run from
    /// re-synthesizing the module, even with unchanged inputs.
    #[test]
    fn post_synth_util_updates_total_area_after_a_malformed_report() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path();
        setup_work_dir(work, &["Add", "VecAdd"]);
        let mut design = fixtures::vadd_design();
        let sources = fixtures::staged(work, &design);
        let path = crate::util::utf8(post_syn_rpt_path(work, "Add"));
        let settings = path.with_extension("settings");
        let runner = MockToolRunner::new();
        let mut run = || {
            emit_post_synth_util(
                work,
                &mut design,
                "xcu250-figd2104-2L-e",
                None,
                &runner,
                &sources,
                None,
            )
        };

        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_download(path.clone(), b"truncated".to_vec());
        run().expect_err("no utilization rows");
        assert!(path.is_file() && !settings.exists());

        fixtures::age_cache(work, &path);
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_download(path.clone(), sample_rpt("Add").into_bytes());
        run().expect("retry with a complete report");
        assert!(settings.is_file());
        assert_eq!(runner.calls().len(), 2);

        fs::write(&path, "corrupted after publication").unwrap();
        run().expect_err("unreadable cached report");
        assert!(!settings.exists());
        let calls = runner.calls();
        assert_eq!(calls.len(), 2, "cached report was checked");
        assert!(calls.iter().all(|call| call.program == "vivado"));

        let add = design.tasks.get("Add").expect("Add task present");
        assert_eq!(add.total_area.expect("total area").lut, 100);
        assert_eq!(add.total_area.expect("total area").ff, 200);
        assert_eq!(add.total_area.expect("total area").dsp, 3);
        assert_eq!(add.total_area.expect("total area").uram, 1);
        // BRAM_18K = RAMB36*2 + RAMB18 = 4*2 + 5 = 13
        assert_eq!(add.total_area.expect("total area").bram_18k, 13);
    }

    /// When the report mtime is newer than all staged dependencies, the
    /// run is skipped — so a runner with no queued responses would error out
    /// if the call happened, proving the skip.
    #[test]
    fn post_synth_util_skips_stale_report() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path();
        setup_work_dir(work, &["Add", "VecAdd"]);
        let mut design = fixtures::vadd_design();

        let rpt_path = post_syn_rpt_path(work, "Add");
        let src_path = work.join(crate::tapacc::REWRITTEN_DIR).join("Add.cpp");
        seed_report(work, "Add", "xcu250-figd2104-2L-e");
        fixtures::age_cache(work, &rpt_path);
        // Verify ordering: rpt must be strictly newer than the source.
        let src_mtime = fs::metadata(&src_path).and_then(|m| m.modified()).unwrap();
        let rpt_mtime = fs::metadata(&rpt_path).and_then(|m| m.modified()).unwrap();
        assert!(
            rpt_mtime > src_mtime,
            "seed invariant: rpt must be newer than the source for skip test",
        );

        // MockToolRunner with no queued responses: any `.run(...)` call
        // surfaces a `ToolFailure`, so a pass here proves the skip.
        let runner = MockToolRunner::new();
        let sources = fixtures::staged(work, &design);
        emit_post_synth_util(
            work,
            &mut design,
            "xcu250-figd2104-2L-e",
            None,
            &runner,
            &sources,
            None,
        )
        .expect("stale-report skip path must succeed");

        assert!(runner.calls().is_empty(), "Vivado must not be invoked");
        // But the rpt is still parsed and applied.
        let add = design.tasks.get("Add").expect("Add task");
        assert_eq!(add.total_area.expect("total area").lut, 100);
    }

    #[test]
    fn post_synth_util_uses_mirrored_headers_for_freshness() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path();
        setup_work_dir(work, &["Add", "VecAdd"]);
        let tree = work.join(crate::tapacc::REWRITTEN_DIR);
        fs::write(tree.join("Add.h"), "#define VALUE 1\n").expect("write header");
        fixtures::write_manifest(work, &["Add.cpp", "Add.h", "VecAdd.cpp"]);

        let part = "xcu250-figd2104-2L-e";
        let mut design = fixtures::vadd_design();
        let sources = fixtures::staged(work, &design);
        seed_report(work, "Add", part);
        let rpt_path = crate::util::utf8(post_syn_rpt_path(work, "Add"));

        // The settings and complete RTL tree still match. An edit or a
        // deletion after staging must independently invalidate the report.
        for update in [Some("#define VALUE 2\n"), None] {
            fixtures::age_cache(work, &rpt_path);
            if let Some(text) = update {
                fs::write(tree.join("Add.h"), text).expect("update header");
            } else {
                fs::remove_file(tree.join("Add.h")).expect("remove header");
            }
            let runner = MockToolRunner::new();
            runner.push_ok("vivado", ToolOutput::default());
            runner.attach_download(rpt_path.clone(), sample_rpt("Add").into_bytes());
            emit_post_synth_util(work, &mut design, part, None, &runner, &sources, None)
                .expect("changed header must rerun post-synth utilization");
            assert_eq!(runner.calls().len(), 1, "header change: {update:?}");
        }
    }

    #[test]
    fn post_synth_util_honors_parallel_jobs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path();
        setup_work_dir(work, &["Add", "Mul", "VecAdd"]);
        let mut design = two_child_design();
        let runner = ConcurrentVivadoRunner::new(2);
        let sources = fixtures::staged(work, &design);

        emit_post_synth_util(
            work,
            &mut design,
            "xcu250-figd2104-2L-e",
            Some(2),
            &runner,
            &sources,
            None,
        )
        .expect("parallel post-synth utilization");

        assert_eq!(
            runner.max_active.load(Ordering::SeqCst),
            2,
            "--jobs=2 must allow two concurrent Vivado runs"
        );
        for task in ["Add", "Mul"] {
            assert_eq!(
                design.tasks[task].total_area.expect("total area").lut,
                100,
                "result for {task} must be folded into the matching task"
            );
        }
    }

    #[test]
    fn build_report_util_tcl_substitutes_placeholders() {
        let tcl = build_report_util_tcl("Add", "xcvu37p-fsvh2892-2L-e");
        assert!(tcl.contains("set_part xcvu37p-fsvh2892-2L-e"));
        assert!(tcl.contains("-mode out_of_context -top Add -part xcvu37p-fsvh2892-2L-e"));
        assert!(tcl.contains("report_utilization -file $rpt_file -hierarchical"));
    }

    #[test]
    fn top_task_child_names_covers_direct_children() {
        let design = fixtures::vadd_design();
        let names = top_task_child_names(&design);
        assert_eq!(names, ["Add"]);
    }
}
