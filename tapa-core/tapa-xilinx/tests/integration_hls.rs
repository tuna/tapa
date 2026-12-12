//! End-to-end HLS integration. Gated `#[ignore]`; the body runs only
//! when the environment supplies either a local Xilinx install or
//! `VARS.local.bzl`-style remote host variables.
//!
//! The standalone kernel checks runner plumbing. The opt-in shared
//! fixture checks one real HLS project per task against the vadd graph.

mod common;

use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use tapa_ir::{ClockPeriod, SynthTarget, TaskGraph};
use tapa_xilinx::{
    csynth_report_path, parse_csynth_xml, run_hls_with_retry, HlsJob, LocalToolRunner,
    RemoteToolRunner, SshSession, ToolInvocation, ToolRunner,
};

fn write_standalone_kernel(dir: &std::path::Path) -> camino::Utf8PathBuf {
    // Tiny C++ kernel HLS synthesises cleanly without any TAPA or
    // vendor headers. Pinned top name is `vadd`.
    let src = common::utf8(dir.join("vadd.cpp"));
    std::fs::write(
        &src,
        b"void vadd(const int* a, const int* b, int* c, int n) {\n\
          #pragma HLS INTERFACE m_axi port=a offset=slave\n\
          #pragma HLS INTERFACE m_axi port=b offset=slave\n\
          #pragma HLS INTERFACE m_axi port=c offset=slave\n\
          #pragma HLS INTERFACE s_axilite port=a bundle=control\n\
          #pragma HLS INTERFACE s_axilite port=b bundle=control\n\
          #pragma HLS INTERFACE s_axilite port=c bundle=control\n\
          #pragma HLS INTERFACE s_axilite port=n bundle=control\n\
          #pragma HLS INTERFACE s_axilite port=return bundle=control\n\
          for (int i = 0; i < n; ++i) c[i] = a[i] + b[i];\n\
        }\n",
    )
    .expect("write vadd.cpp");
    src
}

fn run_vadd_hls<R: ToolRunner>(runner: &R) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = write_standalone_kernel(tmp.path());
    let reports = common::utf8(tmp.path().join("reports"));
    let hdl = common::utf8(tmp.path().join("hdl"));
    let job = HlsJob::builder()
        .task_name("vadd".into())
        .srcs(vec![src])
        .cflags(vec!["-std=c++17".into()])
        .target_part("xcu250-figd2104-2L-e".into())
        .top_name("vadd".into())
        .clock_period(ClockPeriod::from_picoseconds(3330))
        .reports_out_dir(reports.clone())
        .hdl_out_dir(hdl.clone())
        .build();
    let out = match run_hls_with_retry(runner, &job, 3, None) {
        Ok(out) => out,
        Err(e) => panic!(
            "real run_hls must succeed against vadd fixture — err: {e}\n\
             details: {e:?}"
        ),
    };
    assert!(
        !out.verilog_files.is_empty(),
        "no HDL produced; stdout={}",
        out.stdout
    );
    assert!(
        !out.report_paths.is_empty(),
        "no reports produced; stdout={}",
        out.stdout
    );
    // Real HLS artifacts must land in the caller-visible output dirs:
    // `run_hls` copies `project/<solution>/syn/report` and
    // `.../syn/verilog` onto the paths the caller provides.
    assert!(
        reports.is_dir(),
        "reports_out_dir missing: {}",
        reports.as_str()
    );
    assert!(hdl.is_dir(), "hdl_out_dir missing: {}", hdl.as_str());
    let csynth_xml_canonical = reports.join("vadd_csynth.xml");
    let csynth_xml_current = reports.join("vadd.csynth.xml");
    assert!(
        csynth_xml_canonical.is_file() || csynth_xml_current.is_file(),
        "csynth.xml not staged under {}",
        reports.as_str()
    );
    let has_verilog = std::fs::read_dir(&hdl)
        .expect("read hdl_out_dir")
        .filter_map(Result::ok)
        .any(|ent| {
            ent.path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "v" || e == "sv" || e == "vhd")
        });
    assert!(has_verilog, "no HDL files under {}", hdl.as_str());
}

/// Account for every generated file, including tool-specific reports,
/// loop modules and IP sidecars. Only the task interfaces have stable names.
fn check_inventory(source: &Utf8Path, staged: &Utf8Path, listed: &[Utf8PathBuf]) {
    let inventory = |dir: &Utf8Path| {
        let mut files = walkdir::WalkDir::new(dir)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| staged.join(common::utf8(entry.path().strip_prefix(dir).unwrap())))
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    assert_eq!(listed, inventory(source), "incomplete harvest of {source}");
    assert_eq!(listed, inventory(staged), "incorrect inventory of {staged}");
}

#[test]
#[ignore = "requires real vitis_hls + TAPA tapa-lib include on the runner"]
fn vitis_hls_round_trips_shared_vadd_fixture() {
    if common::should_skip_without_env() {
        eprintln!("integration_hls: no XILINX_HLS and no REMOTE_HOST; skipping");
        return;
    }
    if std::env::var("TAPA_SHARED_VADD_HLS").ok().as_deref() != Some("1") {
        eprintln!("integration_hls: TAPA_SHARED_VADD_HLS=1 not set; skipping shared vadd fixture");
        return;
    }

    let root = common::repo_root();
    let tapa_lib = root.join("tapa-lib");
    let vadd_cpp = root.join("tests/apps/vadd/vadd.cpp");
    assert!(
        tapa_lib.join("tapa.h").is_file(),
        "missing {tapa_lib}/tapa.h"
    );
    assert!(vadd_cpp.is_file(), "missing {vadd_cpp}");

    let graph = TaskGraph::from_json(include_str!("../../testdata/task-graph/vadd.json")).unwrap();
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "../testdata/xilinx/real/vadd_shared_hls_golden.json"
    ))
    .unwrap();
    let expected = &golden["csynth"];
    assert_eq!(expected["top"], graph.top);
    let tasks = graph.tasks.keys().collect::<Vec<_>>();
    assert_eq!(golden["tasks"], serde_json::json!(tasks));
    let children: Vec<_> = graph.tasks[&graph.top]
        .invocations()
        .map(|(name, _, _)| name)
        .collect();
    assert_eq!(golden["top_invocations"], serde_json::json!(children));

    let runner: Box<dyn ToolRunner> = if let Some(cfg) = common::has_remote_config() {
        let session = Arc::new(SshSession::new(cfg));
        session.ensure_established().expect("ssh setup");
        Box::new(RemoteToolRunner::new(session))
    } else {
        Box::new(LocalToolRunner::new())
    };

    // This fixture uses the original translation unit with one HLS top
    // per task definition. The two Mmap2Stream instances share a module.
    let mut cflags = graph.cflags.clone();
    cflags.extend([
        format!("-I{tapa_lib}"),
        "-DAP_INT_MAX_W=4096".into(),
        "-DTAPA_TARGET_DEVICE_".into(),
        "-DTAPA_TARGET_XILINX_HLS_".into(),
    ]);
    let mut hdl = Vec::new();
    let mut reports = Vec::new();
    for name in tasks {
        assert_eq!(graph.tasks[name].synth, SynthTarget::Hls);
        let tmp = tempfile::tempdir().unwrap();
        let stage = common::utf8(tmp.path());
        let job = HlsJob::builder()
            .task_name(name.clone())
            .srcs(vec![vadd_cpp.clone()])
            .cflags(cflags.clone())
            .target_part("xcu250-figd2104-2L-e".into())
            .top_name(name.clone())
            .clock_period(ClockPeriod::from_picoseconds(3330))
            .reports_out_dir(stage.join("reports"))
            .hdl_out_dir(stage.join("hdl"))
            .build();
        let out = run_hls_with_retry(runner.as_ref(), &job, 3, Some(&stage))
            .unwrap_or_else(|error| panic!("HLS failed for {name}: {error}"));
        let syn = stage.join("project").join(name).join("syn");
        check_inventory(&syn.join("report"), &job.reports_out_dir, &out.report_paths);
        check_inventory(&syn.join("verilog"), &job.hdl_out_dir, &out.verilog_files);

        // Parse the installed report as well as the original. Vitis uses
        // both TopModelName and TopModuleName for the same field.
        let xml = csynth_report_path(&job.reports_out_dir, name);
        let report = parse_csynth_xml(&std::fs::read(&xml).unwrap()).unwrap();
        assert_eq!(report, out.csynth);
        assert_eq!(report.top, *name);
        assert_eq!(expected["part"], report.part);
        assert_eq!(
            expected["target_clock_period_ns"],
            report.target_clock_period_ns
        );
        if let Some(period) = expected["estimated_clock_period_ns"].as_str() {
            assert_eq!(report.estimated_clock_period_ns, period);
        } else {
            assert!(!report.estimated_clock_period_ns.is_empty());
        }
        reports.push(xml.file_name().unwrap().to_owned());

        let basename = format!("{name}.v");
        let body = std::fs::read_to_string(job.hdl_out_dir.join(&basename)).unwrap();
        for marker in golden["hdl_content_markers"][&basename].as_array().unwrap() {
            assert!(
                body.contains(marker.as_str().unwrap()),
                "{basename} missing {marker}"
            );
        }
        hdl.push(basename);
    }
    assert_eq!(golden["hdl_module_basenames"], serde_json::json!(hdl));
    assert_eq!(
        golden["per_task_report_basenames"],
        serde_json::json!(reports)
    );
}

#[test]
#[ignore = "requires real vitis_hls or configured remote host"]
fn vitis_hls_round_trips_vadd_fixture() {
    if common::should_skip_without_env() {
        eprintln!("integration_hls: no XILINX_HLS and no REMOTE_HOST; skipping");
        return;
    }
    if let Some(cfg) = common::has_remote_config() {
        let session = Arc::new(SshSession::new(cfg));
        session.ensure_established().expect("ssh setup");
        let runner = RemoteToolRunner::new(session);
        // Cheap preflight so that if the remote is wedged we produce a
        // readable failure at the -version step before starting HLS.
        let ver = runner
            .run(&ToolInvocation::new("vitis_hls").arg("-version"))
            .expect("vitis_hls -version preflight");
        assert!(
            ver.stdout.contains("Vitis HLS") || ver.stderr.contains("Vitis HLS"),
            "vitis_hls not reachable on remote: {}{}",
            ver.stdout,
            ver.stderr
        );
        run_vadd_hls(&runner);
    } else {
        run_vadd_hls(&LocalToolRunner::new());
    }
}
