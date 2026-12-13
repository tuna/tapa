//! Vitis HLS orchestration.
//!
//! Implements TCL emission, invocation via a `ToolRunner`, report parsing,
//! and a bounded retry wrapper keyed on transient-failure substrings.

use std::time::Duration;

use crate::ToolValue;
use backon::{BlockingRetryable, ExponentialBuilder};
use camino::Utf8PathBuf;
use tapa_ir::ClockPeriod;
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};
use crate::tools::hls::report::{normalize_hls_report_text, parse_csynth_xml, CsynthReport};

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
    pub task_name: String,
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

impl HlsJob {
    /// Exact synthesis inputs other than source contents (checked by mtime).
    /// Include the rendered script so changes to built-in Tcl also invalidate
    /// cached output. Debug escaping keeps paths and flag boundaries distinct.
    pub fn cache_key(&self) -> Result<String> {
        Ok(format!(
            "tapa-hls-cache-v1\n{}\n{:?}\n{:?}\n",
            build_hls_tcl(self)?,
            self.srcs,
            self.cflags,
        ))
    }

    /// Pass files and flags through the Tcl environment so a remote
    /// tool can relocate only their typed paths. Upload source directories
    /// for sibling headers and every existing include directory.
    fn add_inputs(&self, inv: &mut ToolInvocation) {
        let flags = kernel_flags(&self.cflags);
        inv.env.insert(
            "TAPA_KERNEL_COUNT".into(),
            self.srcs.len().to_string().into(),
        );
        for (index, src) in self.srcs.iter().enumerate() {
            let upload = src
                .parent()
                .filter(|p| p.is_absolute() && p.is_dir())
                .unwrap_or(src);
            inv.uploads.push(upload.to_owned());
            inv.env
                .insert(format!("TAPA_KERNEL_PATH_{index}"), ToolValue::path(src));
            inv.env
                .insert(format!("TAPA_KERNEL_CFLAGS_{index}"), flags.clone());
        }
        inv.uploads.extend(
            flags
                .paths()
                .map(crate::util::absolutize)
                .filter(|p| p.is_dir()),
        );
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

/// Vitis reads one Tcl string. Keep every literal byte and mark just
/// the include path in each fused or split `-I` / `-isystem` argument.
fn kernel_flags(cflags: &[String]) -> ToolValue {
    let mut split = false;
    let flags = cflags.iter().map(|text| {
        let flag = text.trim();
        let path = if std::mem::take(&mut split) {
            flag
        } else {
            let Some(value) = flag
                .strip_prefix("-isystem")
                .or_else(|| flag.strip_prefix("-I"))
            else {
                return text.as_str().into();
            };
            split = value.is_empty();
            value.trim()
        };
        if path.is_empty() {
            return text.as_str().into();
        }
        let end = text.trim_end().len();
        let prefix = &text[..end - path.len()];
        ToolValue::join(
            [ToolValue::prefixed_path(prefix, path), text[end..].into()],
            "",
        )
    });
    ToolValue::join(flags, " ")
}

/// Build the Vitis HLS TCL script for the given job.
///
/// The command sequence: `open_project` → `set_top` → `add_files`
/// (one per `TAPA_KERNEL_*` env entry) → `open_solution` → `set_part`
/// → `create_clock` → `config_compile` → `config_interface` →
/// `{other_configs}` → `config_rtl` → `csynth_design` → `exit`.
pub(crate) fn build_hls_tcl(job: &HlsJob) -> Result<String> {
    #[derive(askama::Template)]
    #[template(path = "run_hls.tcl.j2", escape = "none")]
    struct Template<'a> {
        top: &'a str,
        solution: &'a str,
        part: &'a str,
        clock: ClockPeriod,
        other: &'a str,
    }
    if job.srcs.is_empty() {
        return Err(XilinxError::HlsReportParse(format!(
            "HLS job for task `{}` lists no source files",
            job.task_name
        )));
    }
    let other = if job.other_configs.is_empty() {
        String::new()
    } else {
        format!("{}\n", job.other_configs)
    };
    askama::Template::render(&Template {
        top: &job.top_name,
        solution: &job.top_name,
        part: &job.target_part,
        clock: job
            .clock_period
            .require_target()
            .map_err(|e| XilinxError::InvalidFrequency(e.to_string()))?,
        other: &other,
    })
    .map_err(|e| XilinxError::Template(e.to_string()))
}

enum RetryError {
    Transient,
    Fatal(XilinxError),
}

/// Run a single Vitis HLS invocation inside `stage_dir`. The runner
/// executes with cwd set to `stage_dir`; after the tool exits, the
/// `project/<solution>/syn/` subtree lives at
/// `stage_dir/project/<solution>/syn` on local runners or inside
/// the runner's remote work dir on remote runners (pulled back in
/// place via the invocation's `downloads`).
fn run_hls_attempt(
    runner: &dyn ToolRunner,
    job: &HlsJob,
    stage_dir: &camino::Utf8Path,
) -> Result<ToolOutput> {
    let tcl = build_hls_tcl(job)?;
    let tcl_path = stage_dir.join("run_hls.tcl");
    fs_err::write(&tcl_path, tcl.as_bytes())?;
    let mut inv = ToolInvocation::new("vitis_hls")
        .arg("-f")
        .arg(ToolValue::path(&tcl_path))
        .with_cwd_and_home(stage_dir);
    inv.uploads.push(tcl_path);
    job.add_inputs(&mut inv);
    inv.downloads.push(stage_dir.to_path_buf());
    runner.run(&inv)
}

fn normalize_staged_reports(files: &[Utf8PathBuf]) -> std::io::Result<()> {
    for path in files {
        if !matches!(path.extension(), Some("xml" | "rpt")) {
            continue;
        }
        let bytes = fs_err::read(path)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let normalized = normalize_hls_report_text(text);
            if normalized != text {
                fs_err::write(path, normalized)?;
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
    // The runner already ensured the HLS project tree is on the
    // local filesystem (Local: it wrote directly under `cwd`; Remote:
    // `run_once` downloaded `cwd` back into place via the rootfs
    // mirror). We just need to copy the caller-facing slices out.
    let syn_rel: Utf8PathBuf = ["project", &job.top_name, "syn"].iter().collect();

    // Validate the fresh project before replacing the previous output. An
    // old report or helper module must never make an incomplete run succeed.
    let syn_abs = stage_dir.join(&syn_rel);
    let reports = syn_abs.join("report");
    let hdl = syn_abs.join("verilog");
    let report_xml = crate::tools::hls::report::csynth_report_path(&reports, &job.top_name);
    let bytes = fs_err::read(&report_xml).map_err(|_| {
        XilinxError::HlsReportParse(format!("missing csynth.xml at {}", report_xml.as_str()))
    })?;
    let csynth = parse_csynth_xml(&bytes)?;
    if !has_verilog(&hdl)? {
        return Err(XilinxError::ToolFailure {
            program: "vitis_hls".into(),
            code: 0,
            stderr: format!("no HDL output produced in {}", hdl.as_str()),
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

/// Fresh synthesis must provide a top-level Verilog file. Inspect every
/// entry so a directory error cannot certify a partially readable project.
fn has_verilog(dir: &camino::Utf8Path) -> std::io::Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    let mut found = false;
    for entry in fs_err::read_dir(dir)? {
        let entry = entry?;
        found |=
            entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "v");
    }
    Ok(found)
}

/// Bounded retry wrapper keyed on the production transient-failure
/// predicate. Retries back off exponentially; `sleep` receives each backoff
/// delay — production passes [`std::thread::sleep`], tests a recorder, so
/// unit tests drive the budget to exhaustion without waiting out the real
/// schedule.
fn run_hls_with_retry_impl(
    runner: &dyn ToolRunner,
    job: &HlsJob,
    max_attempts: u32,
    stage: Option<&camino::Utf8Path>,
    sleep: impl Fn(Duration) + 'static,
) -> Result<HlsOutput> {
    let max_attempts = max_attempts.max(1);
    let backoff = ExponentialBuilder::default()
        .with_min_delay(Duration::from_millis(500))
        .with_max_delay(Duration::from_secs(30))
        .with_max_times(max_attempts.saturating_sub(1) as usize);

    let result = (|| -> std::result::Result<HlsOutput, RetryError> {
        // Keep the temporary directory alive through both synthesis and harvest.
        let (stage_path, _guard) = if let Some(path) = stage {
            (path.to_path_buf(), None)
        } else {
            let dir = tempfile::tempdir().map_err(|e| RetryError::Fatal(XilinxError::Io(e)))?;
            (crate::util::utf8(dir.path()), Some(dir))
        };
        let out = run_hls_attempt(runner, job, &stage_path).map_err(RetryError::Fatal)?;
        if out.exit_code == 0 {
            return harvest_and_stage(job, &stage_path, out).map_err(RetryError::Fatal);
        }
        if !is_transient_hls_output(&out.stdout) {
            return Err(RetryError::Fatal(super::tool_failure("vitis_hls", out)));
        }
        Err(RetryError::Transient)
    })
    .retry(backoff)
    .when(|err| matches!(err, RetryError::Transient))
    .sleep(sleep)
    .call();

    match result {
        Ok(output) => Ok(output),
        Err(RetryError::Fatal(e)) => Err(e),
        Err(RetryError::Transient) => Err(XilinxError::HlsRetryExhausted {
            attempts: max_attempts,
        }),
    }
}

/// Run Vitis HLS with bounded retries. Each attempt gets a fresh temporary
/// directory unless the caller supplies a persistent stage to keep the project
/// and logs. The caller owns cleanup of a persistent stage, reused across retries.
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
    use crate::runtime::process::{MockToolRunner, ToolOutput};
    use std::time::Duration;

    fn fixture_job(tmp: &camino::Utf8Path) -> HlsJob {
        HlsJob::builder()
            .task_name("k".into())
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
        let mut inv = ToolInvocation::default();
        job.add_inputs(&mut inv);
        inv
    }

    /// Injected sleeper for retry tests: exercises the backoff schedule
    /// without waiting it out.
    fn no_sleep(_: Duration) {}

    #[test]
    fn tcl_contains_required_steps() {
        let job = fixture_job(camino::Utf8Path::new("/tmp"));
        let tcl = build_hls_tcl(&job).unwrap();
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
        // The TCL template must iterate the
        // `TAPA_KERNEL_*` env entries instead of splicing absolute
        // `cpp_source` / cflags into the body. Baking absolute paths
        // makes the TCL non-portable to a remote rootfs.
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = vec![Utf8PathBuf::from("/abs/local/kernel/k.cpp")];
        job.cflags = vec!["-I/abs/local/kernel/include".into(), "-DSOMETHING=1".into()];
        let tcl = build_hls_tcl(&job).unwrap();
        assert!(
            !tcl.contains("/abs/local/kernel/k.cpp"),
            "TCL must not bake in the local kernel path: {tcl}"
        );
        assert!(
            !tcl.contains("-I/abs/local/kernel/include"),
            "TCL must not bake in the local include dir: {tcl}"
        );
        assert!(
            tcl.contains("TAPA_KERNEL_COUNT"),
            "TCL must iterate TAPA_KERNEL_* env entries: {tcl}"
        );
        assert!(
            tcl.contains("TAPA_KERNEL_PATH_"),
            "TCL must read per-index kernel path env: {tcl}"
        );
        assert!(
            tcl.contains("TAPA_KERNEL_CFLAGS_"),
            "TCL must read per-index cflags env: {tcl}"
        );
    }

    #[test]
    fn kernel_env_entries_emit_one_pair_per_src() {
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = vec![
            Utf8PathBuf::from("/abs/src/a.cpp"),
            Utf8PathBuf::from("/abs/src/sub/b.cpp"),
        ];
        job.cflags = vec!["-I/abs/inc".into(), "-DFOO=/abs/inc".into()];
        let env = kernel_inputs(&job).env;
        let lookup = |key: &str| env[key].to_string();
        let flags = &env["TAPA_KERNEL_CFLAGS_0"];
        assert_eq!(
            flags.render(|path| format!("/remote{path}")),
            "-I/remote/abs/inc -DFOO=/abs/inc"
        );
        // One count, one PATH/CFLAGS pair per src, shared cflags value.
        assert_eq!(lookup("TAPA_KERNEL_COUNT"), "2");
        assert_eq!(lookup("TAPA_KERNEL_PATH_0"), "/abs/src/a.cpp");
        assert_eq!(lookup("TAPA_KERNEL_PATH_1"), "/abs/src/sub/b.cpp");
        assert_eq!(lookup("TAPA_KERNEL_CFLAGS_0"), "-I/abs/inc -DFOO=/abs/inc");
        assert_eq!(lookup("TAPA_KERNEL_CFLAGS_1"), "-I/abs/inc -DFOO=/abs/inc");
    }

    #[test]
    fn empty_srcs_job_is_rejected_up_front() {
        let mut job = fixture_job(camino::Utf8Path::new("/tmp"));
        job.srcs = Vec::new();
        let err = build_hls_tcl(&job).unwrap_err();
        assert!(
            err.to_string().contains("lists no source files"),
            "got: {err}"
        );
    }

    #[test]
    fn kernel_include_dirs_absolutizes_relative_dirs() {
        let td = tempfile::tempdir().unwrap();
        let root = crate::util::utf8(td.path());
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
        let uploads = kernel_inputs(&job).uploads;
        assert_eq!(uploads.len(), 6);
        assert_eq!(uploads[0], root);
        assert_eq!(uploads[1..5], vec![existing; 4]);
        assert_eq!(uploads[5], crate::util::absolutize("."));
    }

    #[test]
    fn harvested_reports_normalize_run_varying_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let work = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let job = fixture_job(&work);
        let stage = work.join("stage");
        let syn = stage.join("project/k/syn");
        fs_err::create_dir_all(syn.join("report")).unwrap();
        fs_err::create_dir_all(syn.join("verilog")).unwrap();
        fs_err::write(
            syn.join("verilog/k.v"),
            "module k; endmodule
",
        )
        .unwrap();
        fs_err::write(
            syn.join("report/k_csynth.xml"),
            r#"<profile><UserAssignments><TopModelName>k</TopModelName><Part>xcu250</Part><TargetClockPeriod>3.33</TargetClockPeriod></UserAssignments><PerformanceEstimates><SummaryOfTimingAnalysis><EstimatedClockPeriod>2.0</EstimatedClockPeriod></SummaryOfTimingAnalysis><SourceLocation>/src/k.cpp:7</SourceLocation><row id="17" col0="read"/><ToolHeader>/tmp/sandbox/abc/tapa.runfiles/_main/tapa-lib/tapa/xilinx/hls/stream.h:99</ToolHeader></PerformanceEstimates></profile>"#,
        )
        .unwrap();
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
        let work = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let job = fixture_job(&work);
        let stage = work.join("stage");
        let syn = stage.join("project/k/syn");
        fs_err::create_dir_all(syn.join("report")).unwrap();
        fs_err::create_dir_all(syn.join("verilog")).unwrap();
        let report = syn.join("report/k_csynth.xml");
        fs_err::write(
            &report,
            "<profile><UserAssignments><TopModelName>k</TopModelName><Part>xcu250</Part><TargetClockPeriod>3.33</TargetClockPeriod></UserAssignments><PerformanceEstimates><SummaryOfTimingAnalysis><EstimatedClockPeriod>2.0</EstimatedClockPeriod></SummaryOfTimingAnalysis></PerformanceEstimates></profile>",
        )
        .unwrap();
        fs_err::write(syn.join("verilog/k.v"), "module k; endmodule").unwrap();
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

        fs_err::remove_file(&report).unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default())
            .expect_err("the previous report must not certify a new incomplete project");
        assert!(job.reports_out_dir.join("k_csynth.xml").is_file());
        fs_err::copy(job.reports_out_dir.join("k_csynth.xml"), &report).unwrap();
        fs_err::remove_dir_all(syn.join("verilog")).unwrap();
        harvest_and_stage(&job, &stage, ToolOutput::default())
            .expect_err("old HDL must not substitute for missing new HDL");
        assert!(job.hdl_out_dir.join("k.v").is_file());
    }

    #[test]
    fn run_hls_attempt_env_and_uploads_wire_kernel_metadata() {
        // Drive a MockToolRunner that records the ToolInvocation so
        // we can assert the upload list includes the source directory
        // and every include dir referenced by `-I/-isystem`, and that
        // the env carries the TAPA_KERNEL_* entries.
        let td = tempfile::tempdir().unwrap();
        let src_dir = Utf8PathBuf::from_path_buf(td.path().join("src")).unwrap();
        let inc_dir = Utf8PathBuf::from_path_buf(td.path().join("inc")).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&inc_dir).unwrap();
        // Two sources sharing one parent dir: both must be announced
        // via `TAPA_KERNEL_PATH_*`, and the shared parent must land in
        // the upload batch exactly once-worth (the remote runner
        // dedupes, but the dir must at least be present).
        fs_err::write(src_dir.join("k1.cpp"), b"void k1(){}").unwrap();
        fs_err::write(src_dir.join("k2.cpp"), b"void k2(){}").unwrap();

        let mut job = fixture_job(&Utf8PathBuf::from_path_buf(td.path().to_path_buf()).unwrap());
        job.srcs = vec![src_dir.join("k1.cpp"), src_dir.join("k2.cpp")];
        job.cflags = vec![format!("-I{}", inc_dir.as_str())];

        let runner = MockToolRunner::new();
        runner.push_ok(
            "vitis_hls",
            ToolOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        let stage = tempfile::tempdir().unwrap();
        let stage_path = Utf8PathBuf::from_path_buf(stage.path().to_path_buf()).unwrap();
        let _ = run_hls_attempt(&runner, &job, &stage_path);
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        let inv = &calls[0];
        assert_eq!(inv.program, "vitis_hls");
        assert_eq!(inv.cwd.as_deref(), Some(stage_path.as_path()));
        assert_eq!(
            inv.env
                .get("TAPA_KERNEL_COUNT")
                .map(ToString::to_string)
                .as_deref(),
            Some("2")
        );
        assert_eq!(
            inv.env
                .get("TAPA_KERNEL_PATH_0")
                .map(|value| Utf8PathBuf::from(value.to_string())),
            Some(src_dir.join("k1.cpp"))
        );
        assert_eq!(
            inv.env
                .get("TAPA_KERNEL_PATH_1")
                .map(|value| Utf8PathBuf::from(value.to_string())),
            Some(src_dir.join("k2.cpp"))
        );
        assert!(
            inv.env
                .get("TAPA_KERNEL_CFLAGS_1")
                .is_some_and(|c| c.to_string().contains(&format!("-I{}", inc_dir.as_str()))),
            "TAPA_KERNEL_CFLAGS_1 must carry the `-I<inc>` flag"
        );
        assert!(inv.uploads.contains(&src_dir), "src dir not uploaded");
        assert!(inv.uploads.contains(&inc_dir), "include dir not uploaded");
        assert!(
            inv.downloads.contains(&stage_path),
            "stage dir must be in downloads so remote HLS output lands locally"
        );
    }

    #[test]
    fn stderr_only_error_still_retries_when_stdout_transient() {
        // Stderr-only "\nERROR:" does not cancel the retry when
        // stdout contains `Pre-synthesis failed.`.
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap());
        let runner = MockToolRunner::new();
        for _ in 0..3 {
            runner.push_ok(
                "vitis_hls",
                ToolOutput {
                    exit_code: 1,
                    stdout: "Pre-synthesis failed.".into(),
                    stderr: "\nERROR: spurious stderr line".into(),
                },
            );
        }
        let err = run_hls_with_retry_impl(&runner, &job, 3, None, no_sleep).unwrap_err();
        assert!(
            matches!(err, XilinxError::HlsRetryExhausted { attempts: 3 }),
            "expected retry budget to be exhausted, got {err:?}"
        );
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
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap());
        let runner = MockToolRunner::new();
        for _ in 0..3 {
            runner.push_ok(
                "vitis_hls",
                ToolOutput {
                    exit_code: 1,
                    stdout: "Pre-synthesis failed.".into(),
                    stderr: String::new(),
                },
            );
        }
        let err = run_hls_with_retry_impl(&runner, &job, 3, None, no_sleep).unwrap_err();
        assert!(matches!(
            err,
            XilinxError::HlsRetryExhausted { attempts: 3 }
        ));
    }

    #[test]
    fn non_transient_failure_short_circuits() {
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap());
        let runner = MockToolRunner::new();
        runner.push_ok(
            "vitis_hls",
            ToolOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "Syntax error at line 42".into(),
            },
        );
        let err = run_hls_with_retry(&runner, &job, 3, None).unwrap_err();
        assert!(matches!(err, XilinxError::ToolFailure { code: 2, .. }));
    }

    /// A borrowed stage dir is reused across retries without creating or
    /// deleting a tempdir — lets the `--keep-hls-work-dir` flow preserve
    /// the Vitis project after a failure.
    #[test]
    fn in_stage_retry_reuses_caller_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let persistent = Utf8PathBuf::from_path_buf(tmp.path().join("persistent-stage")).unwrap();
        fs_err::create_dir_all(&persistent).unwrap();
        // Put a marker file in the stage dir. After the retry loop
        // exhausts, the dir (and the marker) must still be present —
        // the `--keep-hls-work-dir` contract.
        let marker = persistent.join("MARKER");
        fs_err::write(&marker, b"before").unwrap();

        let job = fixture_job(&Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap());
        let runner = MockToolRunner::new();
        for _ in 0..2 {
            runner.push_ok(
                "vitis_hls",
                ToolOutput {
                    exit_code: 1,
                    stdout: "Pre-synthesis failed.".into(),
                    stderr: String::new(),
                },
            );
        }
        let err =
            run_hls_with_retry_impl(&runner, &job, 2, Some(&persistent), no_sleep).unwrap_err();
        assert!(matches!(
            err,
            XilinxError::HlsRetryExhausted { attempts: 2 }
        ));
        assert!(
            marker.is_file(),
            "in-stage retry must leave the caller-provided dir intact",
        );
    }

    /// The retry loop hands each backoff delay to the injected sleeper; a
    /// recording sleeper keeps unit tests off the real schedule while
    /// pinning the delays to the configured exponential budget.
    #[test]
    fn retry_budget_exhausted_with_zero_delay() {
        let tmp = tempfile::tempdir().unwrap();
        let job = fixture_job(&Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap());
        let runner = MockToolRunner::new();
        for _ in 0..5 {
            runner.push_ok(
                "vitis_hls",
                ToolOutput {
                    exit_code: 1,
                    stdout: "Pre-synthesis failed.".into(),
                    stderr: String::new(),
                },
            );
        }
        let sleeps = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = std::rc::Rc::clone(&sleeps);
        let err = run_hls_with_retry_impl(&runner, &job, 5, None, move |dur| {
            recorded.borrow_mut().push(dur);
        })
        .unwrap_err();
        assert!(matches!(
            err,
            XilinxError::HlsRetryExhausted { attempts: 5 }
        ));
        let sleeps = sleeps.borrow();
        assert_eq!(sleeps.len(), 4, "one backoff delay per retry: {sleeps:?}");
        assert!(
            sleeps
                .iter()
                .all(|&d| (Duration::from_millis(500)..=Duration::from_secs(30)).contains(&d)),
            "delays stay within the configured backoff budget: {sleeps:?}"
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
