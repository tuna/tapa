//! Vitis HLS orchestration.
//!
//! Implements TCL emission, invocation via a `ToolRunner`, report parsing,
//! and a bounded retry wrapper keyed on transient-failure substrings.

use std::time::Duration;

use crate::ToolValue;
use camino::Utf8PathBuf;
use tapa_ir::ClockPeriod;
use typed_builder::TypedBuilder;

use self::report::{csynth_report_path, normalized_report, parse_csynth_xml, CsynthReport};
use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};

pub mod report;

/// A Vitis HLS invocation is considered transient iff its stdout
/// contains `Pre-synthesis
/// failed.` and does **not** contain `\nERROR:`.
#[must_use]
pub(crate) fn is_transient_hls_output(stdout: &str) -> bool {
    stdout.contains("Pre-synthesis failed.") && !stdout.contains("\nERROR:")
}

#[derive(Clone, Debug, TypedBuilder)]
pub struct HlsJob {
    /// The task's translation units, added to the HLS project in
    /// order. Values carry absolute local paths: the remote runner's
    /// path rewriter remaps them into its rootfs mirror.
    #[builder(default)]
    pub srcs: Vec<Utf8PathBuf>,
    pub target_part: String,
    pub top_name: String,
    pub clock_period: ClockPeriod,
    pub reports_out_dir: Utf8PathBuf,
    pub hdl_out_dir: Utf8PathBuf,
    #[builder(default)]
    pub cflags: Vec<String>,
    /// Optional HLS `other_configs` TCL fragment. Appended verbatim.
    #[builder(default)]
    pub other_configs: String,
}

// Vitis rounds the target to two decimal places (3.333 ns becomes
// 3.33 ns). Allow half a unit at the precision the report actually uses.
fn report_clock_matches(reported: &str, requested: ClockPeriod) -> bool {
    let Ok(period) = ClockPeriod::from_nanoseconds_str(reported) else {
        return false;
    };
    let (digits, exponent) = reported.split_once(['e', 'E']).unwrap_or((reported, "0"));
    let decimals = digits
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len())
        .saturating_sub_signed(exponent.parse().unwrap_or_default());
    let tolerance_ps = [500, 50, 5].get(decimals).copied().unwrap_or_default();
    period.picoseconds().abs_diff(requested.picoseconds()) <= tolerance_ps
}

impl HlsJob {
    /// Read the metrics only from the requested synthesis. A matching
    /// filename alone cannot distinguish a misfiled submodule report.
    pub fn parse_report(&self, bytes: &[u8]) -> Result<CsynthReport> {
        let report = parse_csynth_xml(bytes)?;
        if report.top != self.top_name {
            return Err(XilinxError::HlsReportParse(format!(
                "reported top `{}` does not match requested task `{}`",
                report.top, self.top_name
            )));
        }
        if !report.part.eq_ignore_ascii_case(&self.target_part)
            || !report_clock_matches(&report.target_clock_period_ns, self.clock_period)
        {
            return Err(XilinxError::HlsReportParse(format!(
                "HLS report for `{}` does not match requested part {} and clock {} ns (found {} and {} ns)",
                self.top_name, self.target_part, self.clock_period, report.part, report.target_clock_period_ns
            )));
        }
        Ok(report)
    }

    /// Resolve relative inputs once, before the job enters the worker queue.
    /// All attempts use the paths recorded in the key, even if a relative
    /// symlink moves while another task is running.
    pub fn prepare(mut self) -> Result<(Self, String)> {
        for src in &mut self.srcs {
            if src.is_relative() {
                *src = crate::util::absolutize(&*src);
            }
        }
        let mut split = None;
        for flag in &mut self.cflags {
            let Some(("-I" | "-isystem", range)) = ToolValue::kernel_operand(flag, &mut split)
            else {
                continue;
            };
            let path = camino::Utf8Path::new(&flag[range.clone()]);
            if path.is_relative() {
                let resolved = crate::util::absolutize(path);
                flag.replace_range(range, resolved.as_str());
            }
        }
        // Include built-in Tcl and preserve each flag and source boundary.
        let key = format!(
            "tapa-hls-cache-v2\n{}\n{:?}\n{:?}\n",
            self.tcl()?,
            self.srcs,
            self.cflags,
        );
        Ok((self, key))
    }

    /// The cache and the tool use the same validated script. The top
    /// names both the project solution and its synthesis output directory.
    fn tcl(&self) -> Result<String> {
        #[derive(askama::Template)]
        #[template(path = "run_hls.tcl.j2", escape = "none")]
        struct Script<'a> {
            job: &'a HlsJob,
        }

        if self.srcs.is_empty() {
            return Err(XilinxError::HlsReportParse(format!(
                "HLS job for task `{}` lists no source files",
                self.top_name
            )));
        }
        self.clock_period
            .require_target()
            .map_err(|e| XilinxError::InvalidFrequency(e.to_string()))?;
        askama::Template::render(&Script { job: self })
            .map_err(|e| XilinxError::Template(e.to_string()))
    }

    /// The stage is both the working directory and the remote download.
    /// Keep paths in the Tcl environment relocatable. Upload each source
    /// directory for sibling headers and every existing include directory.
    fn stage(&self, dir: &camino::Utf8Path) -> Result<ToolInvocation> {
        let script = dir.join("run_hls.tcl");
        fs_err::write(&script, self.tcl()?)?;
        let mut inv = ToolInvocation::new("vitis_hls")
            .arg("-f")
            .input_arg(ToolValue::path(script))
            .with_cwd_and_home(dir)
            .env("TAPA_KERNEL_COUNT", self.srcs.len().to_string());
        let flags = ToolValue::kernel_flags(&self.cflags);
        for (index, src) in self.srcs.iter().enumerate() {
            let upload = src
                .parent()
                .filter(|p| p.is_absolute() && p.is_dir())
                .unwrap_or(src);
            inv.uploads.push(upload.to_owned());
            inv = inv.env(format!("TAPA_KERNEL_PATH_{index}"), ToolValue::path(src));
        }
        inv.uploads.extend(
            flags
                .paths()
                .map(crate::util::absolutize)
                .filter(|p| p.is_dir()),
        );
        inv.downloads.push(dir.to_owned());
        // Every source shares these flags. Repeating them can exceed the
        // OS argument limit, especially in a single remote shell command.
        Ok(inv.env("TAPA_KERNEL_CFLAGS_0", flags))
    }
}

#[derive(Debug, Clone)]
pub struct HlsOutput {
    pub csynth: CsynthReport,
    /// Sorted paths to all staged HDL files, including nested generator sidecars.
    pub verilog_files: Vec<Utf8PathBuf>,
    /// Sorted paths to all staged reports.
    pub report_paths: Vec<Utf8PathBuf>,
    pub stdout: String,
    pub stderr: String,
}

fn normalize_staged_reports(files: &[Utf8PathBuf]) -> std::io::Result<()> {
    for path in files {
        if !matches!(path.extension(), Some("xml" | "rpt")) {
            continue;
        }
        let bytes = fs_err::read(path)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let normalized = normalized_report(text);
            if normalized != text {
                fs_err::write(path, normalized.as_bytes())?;
            }
        }
    }
    Ok(())
}

fn harvest_and_stage(
    job: &HlsJob,
    stage_dir: &camino::Utf8Path,
    out: ToolOutput,
) -> Result<HlsOutput> {
    // Validate the fresh project before replacing either output slice.
    let syn_abs = stage_dir.join("project").join(&job.top_name).join("syn");
    let reports = syn_abs.join("report");
    let hdl = syn_abs.join("verilog");
    let xml = csynth_report_path(&reports, &job.top_name);
    let bytes = fs_err::read(&xml)
        .map_err(|_| XilinxError::HlsReportParse(format!("missing csynth.xml at {xml}")))?;
    let csynth = job.parse_report(&bytes)?;
    drop(bytes);
    // Inspect all entries so a directory error cannot certify a partial tree.
    let mut found = false;
    if hdl.is_dir() {
        for file in crate::regular_files(&hdl, |_| true) {
            found |= verilog_stem(&file?) == Some(&job.top_name);
        }
    }
    if !found {
        return Err(XilinxError::ToolFailure {
            program: "vitis_hls".into(),
            code: 0,
            stderr: format!("no HDL output produced in {hdl} for `{}.v`", job.top_name),
        });
    }

    let install = |source: &camino::Utf8Path, destination: &camino::Utf8Path| {
        if destination.exists() {
            fs_err::remove_dir_all(destination)?;
        }
        fs_err::create_dir_all(destination)?;
        crate::util::copy_tree(source, destination)
    };
    let report_paths = install(&reports, &job.reports_out_dir)?;
    let verilog_files = install(&hdl, &job.hdl_out_dir)?;
    normalize_staged_reports(&report_paths)?;
    Ok(HlsOutput {
        csynth,
        verilog_files,
        report_paths,
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

/// A task can appear at any depth under the Verilog output directory.
pub fn verilog_stem(path: &std::path::Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_suffix(".v")
}

/// Retry only a transient tool exit. Runner, workspace and harvest
/// errors are final. Drop each temporary project before backing off.
fn run_hls_with_retry_impl(
    runner: &dyn ToolRunner,
    job: &HlsJob,
    max_attempts: u32,
    stage: Option<&camino::Utf8Path>,
    mut sleep: impl FnMut(Duration),
) -> Result<HlsOutput> {
    let attempts = max_attempts.max(1);
    let mut delay = Duration::from_millis(500);
    for retry in 0..attempts {
        if retry != 0 {
            sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(30));
        }
        let (stage_path, _guard) = if let Some(path) = stage {
            // Preserve the failed project without inheriting its RTL or reports.
            let project = path.join("project");
            if retry != 0 && project.try_exists()? {
                let failed = tempfile::Builder::new()
                    .prefix("failed-")
                    .tempdir_in(path)?;
                fs_err::rename(project, failed.path().join("project"))?;
                let _ = failed.keep();
            }
            (path.to_path_buf(), None)
        } else {
            let dir = tempfile::tempdir()?;
            (crate::util::utf8(dir.path()), Some(dir))
        };
        let out = runner.run(&job.stage(&stage_path)?)?;
        if out.exit_code == 0 {
            return harvest_and_stage(job, &stage_path, out);
        }
        if !is_transient_hls_output(&out.stdout) {
            return Err(super::tool_failure("vitis_hls", out));
        }
    }
    Err(XilinxError::HlsRetryExhausted { attempts })
}

/// Run Vitis HLS with bounded retries. Each attempt gets a fresh temporary
/// directory unless the caller supplies a persistent stage to keep the project
/// and logs. Retries archive the failed `project/` under `failed-*/` in that
/// stage. The caller owns cleanup of a persistent stage.
pub fn run_hls_with_retry(
    runner: &dyn ToolRunner,
    job: &HlsJob,
    max_attempts: u32,
    stage: Option<&camino::Utf8Path>,
) -> Result<HlsOutput> {
    run_hls_with_retry_impl(runner, job, max_attempts, stage, std::thread::sleep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::process::MockToolRunner;
    use crate::util::utf8;

    fn fixture_job(tmp: &camino::Utf8Path) -> HlsJob {
        HlsJob::builder()
            .srcs(vec![tmp.join("k.cpp")])
            .cflags(vec!["-I/tmp/inc".into()])
            .target_part("xcu250-figd2104-2L-e".into())
            .top_name("k".into())
            .clock_period(ClockPeriod::from_picoseconds(3330))
            .reports_out_dir(tmp.join("report"))
            .hdl_out_dir(tmp.join("hdl"))
            .build()
    }

    fn kernel_inputs(job: &HlsJob) -> ToolInvocation {
        let stage = tempfile::tempdir().unwrap();
        job.stage(&utf8(stage.path())).unwrap()
    }

    #[test]
    fn tcl_contains_required_steps() {
        let job = fixture_job(camino::Utf8Path::new("/tmp"));
        let tcl = job.tcl().unwrap();
        for step in [
            "open_project \"project\"",
            "set_top k",
            "open_solution \"k\"",
            "create_clock -period 3.33",
            "config_compile -name_max_length 253",
            "config_interface -m_axi_addr64 -m_axi_alignment_byte_size 64",
            "config_rtl -reset_level low -module_auto_prefix",
            "csynth_design",
        ] {
            assert!(tcl.contains(step), "missing TCL step: {step}\nfull:\n{tcl}");
        }
    }

    #[test]
    fn tcl_body_does_not_bake_absolute_kernel_paths() {
        // Absolute local paths cannot be used in a remote rootfs.
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = vec![Utf8PathBuf::from("/abs/local/kernel/k.cpp")];
        job.cflags = vec!["-I/abs/local/kernel/include".into(), "-DSOMETHING=1".into()];
        let tcl = job.tcl().unwrap();
        assert!(
            !tcl.contains("/abs/local/kernel"),
            "local path in Tcl: {tcl}"
        );
        for name in [
            "TAPA_KERNEL_COUNT",
            "TAPA_KERNEL_PATH_",
            "TAPA_KERNEL_CFLAGS_",
        ] {
            assert!(tcl.contains(name), "missing {name} in Tcl: {tcl}");
        }
    }

    #[test]
    fn kernel_env_shares_one_relocatable_flags_value() {
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = vec![
            Utf8PathBuf::from("/abs/src/a.cpp"),
            Utf8PathBuf::from("/abs/src/sub/b.cpp"),
        ];
        job.cflags = vec![
            "-I/abs/my-include".into(),
            "-DFOO=/abs/inc".into(),
            "-isystem".into(),
            "/sys-I".into(),
            "-DN=end-D".into(),
            "-DCOUNT=2".into(),
        ];
        let env = kernel_inputs(&job).env;
        let lookup = |key: &str| env[key].to_string();
        let flags = &env["TAPA_KERNEL_CFLAGS_0"];
        assert_eq!(
            flags.render(|path| format!("/remote{path}")),
            "-I/remote/abs/my-include/ -DFOO=/abs/inc -isystem /remote/sys-I/ -DN=end-D// -DCOUNT=2"
        );
        assert_eq!(lookup("TAPA_KERNEL_COUNT"), "2");
        assert_eq!(lookup("TAPA_KERNEL_PATH_0"), "/abs/src/a.cpp");
        assert_eq!(lookup("TAPA_KERNEL_PATH_1"), "/abs/src/sub/b.cpp");
        assert_eq!(
            lookup("TAPA_KERNEL_CFLAGS_0"),
            "-I/abs/my-include/ -DFOO=/abs/inc -isystem /sys-I/ -DN=end-D// -DCOUNT=2"
        );
        assert!(!env.contains_key("TAPA_KERNEL_CFLAGS_1"));
    }

    #[test]
    fn empty_srcs_job_is_rejected_up_front() {
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = Vec::new();
        let err = job.tcl().unwrap_err();
        assert!(
            err.to_string().contains("lists no source files"),
            "got: {err}"
        );
    }

    #[test]
    fn kernel_include_dirs_absolutizes_relative_dirs() {
        let td = tempfile::tempdir().unwrap();
        let root = utf8(td.path());
        let existing = root.join("inc");
        fs_err::create_dir_all(&existing).unwrap();
        let mut job = fixture_job(&root);
        job.cflags = vec![
            format!("-I{existing}"),
            format!("-isystem{existing}"),
            "-Irelative/should/be/ignored".into(),
            "-I/nonexistent/should/be/ignored".into(),
            "-DJUST_A_DEFINE".into(),
            "-I".into(),
            existing.as_str().into(),
            "-isystem".into(),
            existing.as_str().into(),
            "  -I .  ".into(),
        ];
        let (job, key) = job.prepare().unwrap();
        let inv = kernel_inputs(&job);
        assert_eq!(inv.uploads[0], inv.cwd.unwrap().join("run_hls.tcl"));
        let uploads = &inv.uploads[1..];
        assert_eq!(uploads.len(), 6);
        assert_eq!(uploads[0], root);
        assert_eq!(uploads[1..5], vec![existing; 4]);
        let relative = crate::util::absolutize(".");
        assert_eq!(uploads[5], relative);
        let flag = format!("  -I {relative}  ");
        assert!(key.contains(&format!("{flag:?}")));
        assert!(inv.env["TAPA_KERNEL_CFLAGS_0"].to_string().ends_with(&flag));
    }

    fn write_synthesis(stage: &camino::Utf8Path, metadata: &str) -> Utf8PathBuf {
        let syn = stage.join("project/k/syn");
        fs_err::create_dir_all(syn.join("report")).unwrap();
        fs_err::create_dir_all(syn.join("verilog")).unwrap();
        fs_err::write(syn.join("verilog/k.v"), "module k; endmodule\n").unwrap();
        let xml = format!(
            "<profile><UserAssignments><TopModelName>k</TopModelName><Part>xcu250-figd2104-2L-e</Part>\
             <TargetClockPeriod>3.33</TargetClockPeriod></UserAssignments>\
             <PerformanceEstimates><SummaryOfTimingAnalysis>\
             <EstimatedClockPeriod>2.0</EstimatedClockPeriod></SummaryOfTimingAnalysis>\
             {metadata}</PerformanceEstimates></profile>"
        );
        fs_err::write(syn.join("report/k_csynth.xml"), xml).unwrap();
        syn
    }

    #[test]
    fn harvested_reports_normalize_run_varying_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let work = utf8(tmp.path());
        let job = fixture_job(&work);
        let stage = work.join("stage");
        let syn = write_synthesis(
            &stage,
            "<SourceLocation>/src/k.cpp:7</SourceLocation><row id=\"17\" col0=\"read\"/>\
             <ToolHeader>/tmp/sandbox/abc/tapa.runfiles/_main/\
             tapa-lib/tapa/xilinx/hls/stream.h:99</ToolHeader>",
        );
        fs_err::write(
            syn.join("report/k_csynth.rpt"),
            "== Header\nDate:           Mon Jan 02 03:04:05 2024\n== End\n",
        )
        .unwrap();

        harvest_and_stage(&job, &stage, ToolOutput::default()).expect("harvest");

        let rpt = fs_err::read_to_string(job.reports_out_dir.join("k_csynth.rpt")).unwrap();
        assert!(rpt.contains("Date:           Tue Jan 01 00:00:00 1980"));
        assert!(!rpt.contains("Mon Jan 02 03:04:05 2024"));
        let xml = fs_err::read_to_string(job.reports_out_dir.join("k_csynth.xml")).unwrap();
        assert!(xml.contains(r#"<row id="0" col0="read"/>"#));
        assert!(!xml.contains(r#"row id="17""#));
        assert!(xml.contains("/src/k.cpp:7"));
        assert!(xml.contains("tapa-lib/tapa/xilinx/hls/stream.h:99"));
        assert!(!xml.contains("/tmp/sandbox/abc"));
    }

    #[test]
    fn harvest_replaces_old_outputs_and_rejects_incomplete_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let work = utf8(tmp.path());
        let job = fixture_job(&work);
        let stage = work.join("stage");
        let syn = write_synthesis(&stage, "");
        let report = syn.join("report/k_csynth.xml");
        fs_err::write(syn.join("verilog/obsolete.v"), "module obsolete; endmodule").unwrap();
        fs_err::write(syn.join("report/obsolete.rpt"), "old report").unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default()).unwrap();

        fs_err::remove_file(syn.join("verilog/obsolete.v")).unwrap();
        fs_err::remove_file(syn.join("report/obsolete.rpt")).unwrap();
        fs_err::create_dir_all(syn.join("verilog/inc")).unwrap();
        fs_err::write(syn.join("verilog/inc/k.vh"), "localparam N = 3;").unwrap();
        let output = harvest_and_stage(&job, &stage, ToolOutput::default()).unwrap();
        assert_eq!(
            output.verilog_files,
            [
                job.hdl_out_dir.join("inc/k.vh"),
                job.hdl_out_dir.join("k.v")
            ]
        );
        assert_eq!(
            output.report_paths,
            [job.reports_out_dir.join("k_csynth.xml")]
        );
        assert!(!job.hdl_out_dir.join("obsolete.v").exists());
        assert!(!job.reports_out_dir.join("obsolete.rpt").exists());

        let original = fs_err::read_to_string(&report).unwrap();
        for (from, to) in [("xcu250", "xcu280"), ("3.33", "330e-2")] {
            fs_err::write(&report, original.replace(from, to)).unwrap();
            harvest_and_stage(&job, &stage, ToolOutput::default()).expect_err("foreign report");
            assert_eq!(
                fs_err::read_to_string(&output.report_paths[0]).unwrap(),
                original
            );
        }
        fs_err::remove_file(&report).unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default())
            .expect_err("the previous report must not certify a new incomplete project");
        assert!(job.reports_out_dir.join("k_csynth.xml").is_file());
        fs_err::copy(job.reports_out_dir.join("k_csynth.xml"), &report).unwrap();
        let top = syn.join("verilog/k.v");
        fs_err::rename(&top, syn.join("verilog/helper.v")).unwrap();
        fs_err::write(job.reports_out_dir.join("k_csynth.xml"), "published").unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default()).expect_err("helper without k.v");
        assert!(job.hdl_out_dir.join("k.v").is_file());
        assert_eq!(
            fs_err::read_to_string(job.reports_out_dir.join("k_csynth.xml")).unwrap(),
            "published"
        );
        fs_err::rename(syn.join("verilog/helper.v"), syn.join("verilog/inc/k.v")).unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default()).expect("nested top");
        fs_err::remove_dir_all(syn.join("verilog")).unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default())
            .expect_err("old HDL must not substitute for missing new HDL");
        assert!(job.hdl_out_dir.join("inc/k.v").is_file());
    }

    #[test]
    fn run_hls_attempt_env_and_uploads_wire_kernel_metadata() {
        let td = tempfile::tempdir().unwrap();
        let root = utf8(td.path());
        let src_dir = root.join("src");
        let inc_dir = root.join("inc");
        fs_err::create_dir_all(&src_dir).unwrap();
        fs_err::create_dir_all(&inc_dir).unwrap();
        fs_err::write(src_dir.join("k1.cpp"), b"void k1(){}").unwrap();
        fs_err::write(src_dir.join("k2.cpp"), b"void k2(){}").unwrap();

        let mut job = fixture_job(&root);
        job.srcs = vec![src_dir.join("k1.cpp"), src_dir.join("k2.cpp")];
        job.cflags = vec![format!("-I{inc_dir}")];

        let runner = MockToolRunner::new();
        runner.push_ok("vitis_hls", ToolOutput::default());
        let stage = tempfile::tempdir().unwrap();
        let stage_path = utf8(stage.path());
        write_synthesis(&stage_path, "");
        run_hls_with_retry(&runner, &job, 1, Some(&stage_path)).unwrap();
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        let inv = &calls[0];
        assert_eq!(inv.program, "vitis_hls");
        assert_eq!(inv.cwd.as_deref(), Some(stage_path.as_path()));
        assert_eq!(inv.env["TAPA_KERNEL_COUNT"].to_string(), "2");
        for (i, src) in job.srcs.iter().enumerate() {
            assert_eq!(
                inv.env[&format!("TAPA_KERNEL_PATH_{i}")].to_string(),
                src.as_str()
            );
        }
        let flags = inv.env["TAPA_KERNEL_CFLAGS_0"].to_string();
        assert!(flags.contains(&job.cflags[0]), "missing include in {flags}");
        assert!(inv.uploads.contains(&src_dir), "src dir not uploaded");
        assert!(inv.uploads.contains(&inc_dir), "include dir not uploaded");
        assert!(
            inv.downloads.contains(&stage_path),
            "stage dir must be in downloads so remote HLS output lands locally"
        );
    }

    // Run a full retry budget and record the requested delays without sleeping.
    fn exhaust_retries(attempts: u32, stderr: &str) -> Vec<u128> {
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&utf8(tmp.path()));
        let runner = MockToolRunner::new();
        for _ in 0..attempts {
            runner.push_exit("vitis_hls", 1, "Pre-synthesis failed.", stderr);
        }
        let mut delays = Vec::new();
        let err = run_hls_with_retry_impl(&runner, &job, attempts, None, |delay| {
            delays.push(delay.as_millis());
        })
        .unwrap_err();
        assert!(
            matches!(err, XilinxError::HlsRetryExhausted { attempts: n } if n == attempts),
            "expected {attempts} attempts, got {err:?}"
        );
        assert_eq!(runner.calls().len(), attempts as usize);
        delays
    }

    #[test]
    fn stderr_only_error_still_retries_when_stdout_transient() {
        exhaust_retries(3, "\nERROR: spurious stderr line");
    }

    #[test]
    fn default_transient_predicate_classifies_failures() {
        assert!(is_transient_hls_output("Pre-synthesis failed.\n"));
        // Plain failure with ERROR: is not transient.
        assert!(!is_transient_hls_output(
            "Pre-synthesis failed.\nERROR: bad\n"
        ));
        assert!(!is_transient_hls_output("just a regular failure"));
    }

    #[test]
    fn retry_exhaustion_yields_typed_error() {
        exhaust_retries(3, "");
    }

    #[test]
    fn non_transient_failure_short_circuits() {
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&utf8(tmp.path()));
        let runner = MockToolRunner::new();
        runner.push_exit("vitis_hls", 2, "", "Syntax error at line 42");
        let err = run_hls_with_retry(&runner, &job, 3, None).unwrap_err();
        assert!(matches!(err, XilinxError::ToolFailure { code: 2, .. }));
    }

    #[test]
    fn in_stage_retry_reuses_the_directory_but_needs_its_own_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let work = utf8(tmp.path());
        let job = fixture_job(&work);
        let stage = work.join("stage");
        fs_err::create_dir(&stage).unwrap();
        let marker = stage.join("MARKER");
        fs_err::write(&marker, b"before").unwrap();
        let runner = MockToolRunner::new();
        runner.push_exit("vitis_hls", 1, "Pre-synthesis failed.", "");
        let syn = write_synthesis(&work.join("fixture"), "");
        for file in ["report/k_csynth.xml", "verilog/k.v"] {
            runner.attach_download(
                stage.join("project/k/syn").join(file),
                fs_err::read(syn.join(file)).unwrap(),
            );
        }
        runner.push_exit("vitis_hls", 0, "", "");
        let error = run_hls_with_retry_impl(&runner, &job, 2, Some(&stage), |_| {}).unwrap_err();
        assert!(
            matches!(error, XilinxError::HlsReportParse(msg) if msg.contains("missing csynth.xml"))
        );
        assert!(!job.hdl_out_dir.exists());
        let calls = runner.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.cwd.as_ref() == Some(&stage)));
        assert_eq!(fs_err::read(marker).unwrap(), b"before");
        assert!(fs_err::read_dir(stage).unwrap().any(|entry| entry
            .unwrap()
            .path()
            .join("project/k/syn/verilog/k.v")
            .is_file()));
    }

    #[test]
    fn retry_delays_double_until_the_cap() {
        assert_eq!(
            exhaust_retries(9, ""),
            [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]
        );
    }

    // Vitis passes -cflags as a Tcl string, including literal quotes and spaces.
    fn first_cflags(flags: &[&str]) -> String {
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.cflags = flags.iter().copied().map(str::to_owned).collect();
        kernel_inputs(&job).env["TAPA_KERNEL_CFLAGS_0"].to_string()
    }

    #[test]
    fn cflags_with_spaces_preserved_in_kernel_env() {
        assert_eq!(
            first_cflags(&["-I/tmp/inc", "-DMSG=\"hello world\""]),
            "-I/tmp/inc -DMSG=\"hello world\""
        );
    }

    #[test]
    fn cflags_path_with_spaces_not_shell_quoted() {
        let flag = "-I/path with spaces/include";
        assert_eq!(first_cflags(&[flag]), flag);
    }

    #[test]
    fn cflags_split_include_with_spaces_not_shell_quoted() {
        assert_eq!(
            first_cflags(&["-I", "/path with spaces/include"]),
            "-I /path with spaces/include"
        );
    }

    #[test]
    fn cflags_single_quotes_not_shell_escaped() {
        let flag = "-DMSG='hello'";
        assert_eq!(first_cflags(&[flag]), flag);
    }
}
