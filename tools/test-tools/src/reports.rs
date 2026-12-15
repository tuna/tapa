use serde_json::Value as JsonValue;
use std::fs::File;
use std::path::Path;
use zip::ZipArchive;

use crate::common::{archive_text, Result};

const REPORT_FILES: &[&str] = &[
    "report.json",
    "report.yaml",
    "report/Add/Add_csynth.xml",
    "report/Mmap2Stream/Impl_csynth.xml",
    "report/Mmap2Stream/Mmap2Stream_csynth.xml",
    "report/Stream2Mmap/Impl_csynth.xml",
    "report/Stream2Mmap/Stream2Mmap_csynth.xml",
    "report/VecAdd/VecAdd_csynth.xml",
];

const REPORT_MODULES: &[&str] = &["Add", "Mmap2Stream", "Stream2Mmap"];

pub fn check_xo_reports(path: &Path) -> Result<()> {
    let file =
        File::open(path).map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| format!("failed to read {} as zip: {error}", path.display()))?;

    for report_file in REPORT_FILES {
        archive
            .by_name(report_file)
            .map_err(|_| format!("{} missing {report_file}", path.display()))?;
    }

    let report_json = archive_text(&mut archive, "report.json")?;
    let report_json: JsonValue = serde_json::from_str(&report_json)
        .map_err(|error| format!("invalid report.json: {error}"))?;
    for module in REPORT_MODULES {
        require_synth_source(&report_json, module, "report.json")?;
    }

    let report_yaml = archive_text(&mut archive, "report.yaml")?;
    let report_yaml: serde_yaml::Value = serde_yaml::from_str(&report_yaml)
        .map_err(|error| format!("invalid report.yaml: {error}"))?;
    let report_yaml = serde_json::to_value(&report_yaml)
        .map_err(|error| format!("invalid report.yaml: {error}"))?;
    for module in REPORT_MODULES {
        require_synth_source(&report_yaml, module, "report.yaml")?;
    }

    // Template suffixes vary by HLS version. Each noinline register
    // must add one cycle while accepting a new record every cycle.
    let registers = archive
        .file_names()
        .flatten()
        .filter(|name| {
            name.starts_with("report/Stream2Mmap/")
                && name.contains("reg_impl")
                && name.ends_with("_csynth.xml")
        })
        .map(std::borrow::Cow::into_owned)
        .collect::<Vec<_>>();
    let mut stages = Vec::new();
    for name in registers {
        let xml = archive_text(&mut archive, &name)?;
        let cycles = |tag: &str| -> Result<u32> {
            xml.split_once(tag)
                .and_then(|(_, text)| text.split_once('<')?.0.trim().parse().ok())
                .ok_or_else(|| format!("missing or invalid {tag} in {name}"))
        };
        stages.push([
            cycles("<Best-caseLatency>")?,
            cycles("<Worst-caseLatency>")?,
            cycles("<Interval-min>")?,
            cycles("<Interval-max>")?,
        ]);
    }
    stages.sort_unstable();
    if stages != [1, 2, 3].map(|depth| [depth, depth, 1, 1]) {
        return Err(format!(
            "expected Stream2Mmap register latencies 1, 2, 3 with interval 1, got {stages:?}"
        ));
    }
    Ok(())
}

fn require_synth_source(report: &JsonValue, module: &str, name: &str) -> Result<()> {
    let source = report
        .get("area")
        .and_then(|value| value.get("breakdown"))
        .and_then(|value| value.get(module))
        .and_then(|value| value.get("area"))
        .and_then(|value| value.get("source"))
        .and_then(JsonValue::as_str);
    if source != Some("synth") {
        return Err(format!("{name}: {module} area source is not synth"));
    }
    Ok(())
}
