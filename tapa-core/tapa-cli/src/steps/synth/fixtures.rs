//! Shared synthesis fixtures. Keep task declarations in [`crate::testutil`].

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tapa_ir::{ClockPeriod, Design, Task, TaskInstance, TaskLevel};

use crate::testutil::task;

use super::hls_sources::{
    stage_hls_sources, TaskSources, TREE_MANIFEST_HEADER, TREE_MANIFEST_NAME,
};

pub fn parse_synth(flags: &[&str]) -> super::SynthArgs {
    use clap::Parser;
    super::SynthArgs::try_parse_from(std::iter::once("synth").chain(flags.iter().copied()))
        .expect("parse synth args")
}

/// `count` child instances with empty args and step 0.
pub fn instances(count: usize) -> Vec<TaskInstance> {
    vec![
        TaskInstance {
            name: None,
            args: BTreeMap::new(),
            step: 0,
            position: 0,
        };
        count
    ]
}

/// Write the rewritten-tree ownership manifest covering `entries`.
pub fn write_manifest(work: &Path, entries: &[&str]) {
    let tree = work.join(crate::tapacc::REWRITTEN_DIR);
    fs::create_dir_all(&tree).expect("mkdir rewritten");
    let mut contents = TREE_MANIFEST_HEADER.to_string();
    for entry in entries {
        contents.push_str(entry);
        contents.push('\n');
    }
    fs::write(tree.join(TREE_MANIFEST_NAME), contents).expect("write tree manifest");
}

/// Set the relative order of source, output and subsequent edits without
/// waiting for the filesystem clock to tick.
pub fn set_mtime(path: impl AsRef<Path>, time: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

pub fn backdate_inputs(work: &Path) {
    let older = SystemTime::now() - Duration::from_secs(120);
    for entry in fs::read_dir(work.join(crate::tapacc::REWRITTEN_DIR)).unwrap() {
        set_mtime(entry.unwrap().path(), older);
    }
}

pub fn age_cache(work: &Path, output: impl AsRef<Path>) {
    backdate_inputs(work);
    set_mtime(output, SystemTime::now() - Duration::from_secs(60));
}

/// Stage `design`'s manifest against `work`, mirroring what
/// `run_native` does before the HLS plan pass.
pub fn staged(work: &Path, design: &Design) -> TaskSources {
    stage_hls_sources(work, design).expect("stage sources")
}

/// The first task is the top, independent of alphabetical order.
pub fn design<const N: usize>(tasks: [(&str, Task); N]) -> Design {
    Design {
        schema_version: tapa_ir::graph::SCHEMA_VERSION,
        top: tasks[0].0.into(),
        target: tapa_ir::Target::XilinxHls,
        tasks: tasks
            .into_iter()
            .map(|(name, task)| (name.into(), task))
            .collect(),
        cflags: Vec::new(),
    }
}

pub fn timed_task(name: &str, period_ps: u64, calls: &[(&str, usize)]) -> Task {
    Task {
        level: if calls.is_empty() {
            TaskLevel::Lower
        } else {
            TaskLevel::Upper
        },
        tasks: calls
            .iter()
            .map(|&(name, count)| (name.into(), instances(count)))
            .collect(),
        clock_period: Some(ClockPeriod::from_picoseconds(period_ps)),
        ..task(name)
    }
}

pub fn vadd_design() -> Design {
    design([
        ("VecAdd", timed_task("VecAdd", 3330, &[("Add", 1)])),
        ("Add", task("Add")),
    ])
}

pub fn write_sources(work: &Path, names: &[&str]) {
    let tree = work.join(crate::tapacc::REWRITTEN_DIR);
    fs::create_dir_all(&tree).unwrap();
    let mut files = Vec::new();
    for name in names {
        let src = format!("{name}.cpp");
        fs::write(tree.join(&src), format!("void {name}() {{}}\n")).unwrap();
        files.push(src);
    }
    write_manifest(work, &files.iter().map(String::as_str).collect::<Vec<_>>());
}

pub fn read_report(work: &Path) -> serde_json::Value {
    let text = fs::read_to_string(work.join("report.json")).expect("read report");
    serde_json::from_str(&text).expect("valid report JSON")
}

pub fn stub_module(name: &str) -> String {
    format!(
        "module {name}(\n  input wire ap_clk,\n  input wire ap_rst_n,\n  \
         input wire ap_start,\n  output wire ap_done,\n  output wire ap_idle,\n  \
         output wire ap_ready\n);\nendmodule\n"
    )
}

/// A per-task HLS report, optionally including FF and BRAM counts.
pub fn csynth_xml(top: &str, estimate: &str, counts: Option<(u32, u32)>) -> String {
    let area = counts.map_or_else(String::new, |(ff, bram)| {
        format!(
            "<AreaEstimates><Resources>\
             <BRAM_18K>{bram}</BRAM_18K><FF>{ff}</FF><LUT>0</LUT>\
             </Resources></AreaEstimates>\n"
        )
    });
    format!(
        "<?xml version=\"1.0\"?>\n<profile>\n\
         <UserAssignments><TopModelName>{top}</TopModelName>\
         <Part>xcvu37p</Part><TargetClockPeriod>3.33</TargetClockPeriod></UserAssignments>\n\
         <PerformanceEstimates><SummaryOfTimingAnalysis>\
         <EstimatedClockPeriod>{estimate}</EstimatedClockPeriod>\
         </SummaryOfTimingAnalysis></PerformanceEstimates>\n\
         {area}</profile>\n"
    )
}
