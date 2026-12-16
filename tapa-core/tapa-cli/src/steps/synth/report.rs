//! Top-task `report.json` / `report.yaml` emitter.
//!
//! Synth writes the report after RTL codegen so downstream pack flows
//! (xilinx-vitis `.xo` and xilinx-hls `.zip`) can include it as
//! `report.yaml` at archive root and `report.json` alongside.
//!
//! Schema:
//! ```yaml
//! schema: <tapa version>
//! name: <top task name>
//! performance:
//!   source: hls
//!   clock_period: "<nanoseconds>"   # canonical decimal, e.g. "3.33"
//!   critical_path:        # only when top is upper
//!     <child_task_name>: { ...child performance dict... }
//! area:
//!   source: hls            # "synth" when total_area has non-zero utilization
//!   total: { ...resource dict... }
//!   breakdown:             # only when top is upper
//!     <child_task_name>: { count: <n>, area: { ... } }
//! aie:                     # after a hardware AI Engine build
//!   tiles_used: <n>
//!   plio_map:
//!     <logical_plio_name>:
//!       direction: input   # PL→AIE; output means AIE→PL
//!       column: <interface column>
//!       width_bits: <32|64|128>
//!       channels: <64-bit channels consumed>
//!   per_kernel:
//!     <full_adf_kernel_function_name>:
//!       tile: { column: <n>, row: <n> }
//!       program_bytes: <n>
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Serialize;
use tapa_ir::aie::PLIO_WIDTHS;
use tapa_ir::{AiePartition, AieStreamKind, Area, ClockPeriod, Design, Resource, TaskLevel};
use tapa_xilinx::tools::aie::pl_control::{INPUT_PLIO, OUTPUT_PLIO};
use tapa_xilinx::tools::aie::report::{AieReport, PlioDirection};

use crate::error::{CliError, Result};
use crate::steps::version::VERSION as TAPA_VERSION;

/// Typed report schema mirroring the on-disk format.
#[derive(Debug, Clone, Serialize)]
struct Report<'a> {
    schema: &'a str,
    name: &'a str,
    performance: &'a Performance<'a>,
    area: &'a AreaSection<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aie: Option<&'a AieSection>,
}

/// The hardware AI Engine mapping, enriched with the partition's PLIO widths.
#[derive(Debug, Clone, Serialize)]
pub(super) struct AieSection {
    tiles_used: usize,
    plio_map: BTreeMap<String, AiePlioSection>,
    per_kernel: BTreeMap<String, tapa_xilinx::tools::aie::report::AieKernelReport>,
}

#[derive(Debug, Clone, Serialize)]
struct AiePlioSection {
    direction: PlioDirection,
    column: u32,
    width_bits: u32,
    channels: u64,
}

/// Where a published number came from. Serializes as the wire strings the
/// report schema has always used.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum MetricSource {
    /// The HLS estimate.
    Hls,
    /// A measured post-synthesis value.
    Synth,
}

#[derive(Debug, Clone, Serialize)]
struct Performance<'a> {
    source: MetricSource,
    /// Only the decimal period goes on disk. The CLI also names the task.
    #[serde(serialize_with = "serialize_nanoseconds", rename = "clock_period")]
    critical: (ClockPeriod, Option<&'a str>),
    #[serde(skip_serializing_if = "Option::is_none")]
    critical_path: Option<BTreeMap<&'a str, &'a Self>>,
}

fn serialize_nanoseconds<S: serde::Serializer>(
    (clock, _): &(ClockPeriod, Option<&str>),
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(clock)
}

/// The `area` section of a task's published report: where the numbers came
/// from, the totals, and the per-child breakdown. [`tapa_ir::Area`] is the
/// count model behind `total`.
#[derive(Debug, Clone, Serialize)]
struct AreaSection<'a> {
    source: MetricSource,
    #[serde(serialize_with = "serialize_area")]
    total: Option<Area>,
    #[serde(skip_serializing_if = "Option::is_none")]
    breakdown: Option<BTreeMap<&'a str, BreakdownEntry<'a>>>,
}

#[derive(Debug, Clone, Serialize)]
struct BreakdownEntry<'a> {
    count: usize,
    area: &'a AreaSection<'a>,
}

/// Write `<work_dir>/report.{json,yaml}` for the top task and return the
/// slowest measured task in that report for the command-line summary.
/// `override_schema` (mirrors `--override-report-schema-version`) wins
/// over the baked `VERSION` constant when non-empty.
pub(super) fn write_top_report(
    work_dir: &Path,
    design: &Design,
    override_schema: &str,
    aie: Option<&AieSection>,
) -> Result<Option<(ClockPeriod, String)>> {
    let schema = if override_schema.is_empty() {
        TAPA_VERSION
    } else {
        override_schema
    };
    // Child-first order lets every parent borrow completed summaries.
    // Fixed slots keep each definition at one address. Serialization still
    // visits every path, and dropping the slots never descends the graph.
    let mut storage = vec![None; design.tasks.len()];
    let mut slots = storage.iter_mut();
    let (performance, area) = design
        .try_summarize_hierarchy([design.top.as_str()], |name, task, children| {
            let slot = slots.next().expect("at most one summary per definition");
            Ok::<&TaskReport<'_>, CliError>(slot.insert(task_report(name, task, children)))
        })?
        .get(design.top.as_str())
        .copied()
        .ok_or_else(|| CliError::Report(format!("task `{}` not found in the design", design.top)))?
        .as_ref()
        .map_err(|message| CliError::Report(message.clone()))?;
    let report = Report {
        schema,
        name: &design.top,
        performance,
        area,
        aie,
    };

    let json_str = serde_json::to_string_pretty(&report)
        .map_err(|e| CliError::Report(format!("cannot serialize report.json: {e}")))?;
    fs::write(work_dir.join("report.json"), json_str)?;

    let yaml_str = serde_yaml::to_string(&report)
        .map_err(|e| CliError::Report(format!("cannot serialize report.yaml: {e}")))?;
    fs::write(work_dir.join("report.yaml"), yaml_str)?;
    let (clock, task) = performance.critical;
    Ok(task.map(|name| (clock, name.to_owned())))
}

/// An upper task reports the slowest clock in its subtree and counts each
/// child's effective area once per call. Keep errors with their definition
/// so only active upper-task calls propagate them, in report order.
type TaskReport<'a> = std::result::Result<(Performance<'a>, AreaSection<'a>), String>;

fn task_report<'a>(
    task_name: &'a str,
    task: &'a tapa_ir::Task,
    children: &BTreeMap<&'a str, &'a TaskReport<'a>>,
) -> TaskReport<'a> {
    let upper = task.level == TaskLevel::Upper;
    // Break ties by task name as in the ordered task index. A missing
    // measurement still contributes zero to the published critical path.
    let mut critical = task
        .clock_period
        .map_or((ClockPeriod::ZERO, None), |period| {
            (period, Some(task_name))
        });
    let mut critical_path = BTreeMap::new();
    let mut breakdown = BTreeMap::new();
    for (name, calls) in task.tasks.iter().filter(|(_, calls)| !calls.is_empty()) {
        // Externally provided children contribute no report.
        let Some(child) = children.get(name.as_str()) else {
            continue;
        };
        let (performance, area) = child.as_ref().map_err(Clone::clone)?;
        if performance.critical.0 > critical.0 {
            critical_path.clear();
        }
        critical = critical.max(performance.critical);
        if performance.critical.0 == critical.0 {
            critical_path.insert(name.as_str(), performance);
        }
        let count = calls.len();
        breakdown.insert(name.as_str(), BreakdownEntry { count, area });
    }

    // A post-synthesis measurement wins. Without a local estimate the
    // task is unannotated, even if its children have measurements.
    let (source, total) = match (task.total_area, task.self_area) {
        (Some(total), _) => (MetricSource::Synth, Some(total)),
        (None, None) => (MetricSource::Hls, None),
        (None, Some(mut total)) => {
            for entry in breakdown.values() {
                let Some(child) = entry.area.total else {
                    continue;
                };
                let count = u64::try_from(entry.count).map_err(|error| {
                    format!("task `{task_name}` has too many child instances: {error}")
                })?;
                total = total.checked_add_scaled(child, count).ok_or_else(|| {
                    format!("area overflows while aggregating task `{task_name}`")
                })?;
            }
            (MetricSource::Hls, Some(total))
        }
    };

    Ok((
        Performance {
            source: MetricSource::Hls,
            critical,
            critical_path: upper.then_some(critical_path),
        },
        AreaSection {
            source,
            total,
            breakdown: upper.then_some(breakdown),
        },
    ))
}

/// Join the compiler's logical PLIO placements to the typed partition's
/// widths and directions. Neither side is allowed to have unmatched PLIOs.
pub(super) fn build_aie_section(
    report: AieReport,
    partition: &AiePartition,
    pl_control: bool,
) -> Result<AieSection> {
    use PlioDirection::{Input, Output};

    let mut partition_plios = BTreeMap::new();
    if pl_control {
        partition_plios.insert(INPUT_PLIO, (true, 32));
        partition_plios.insert(OUTPUT_PLIO, (false, 32));
    }
    for stream in &partition.streams {
        let AieStreamKind::Plio { input, width } = stream.kind else {
            continue;
        };
        let name = stream.name.as_str();
        if partition_plios.insert(name, (input, width)).is_some() {
            return Err(CliError::Report(format!(
                "duplicate logical PLIO `{name}` in the AI Engine partition"
            )));
        }
    }
    for &name in partition_plios.keys() {
        if !report.plio_map.contains_key(name) {
            return Err(CliError::Report(format!(
                "AI Engine mapping report is missing logical PLIO `{name}`"
            )));
        }
    }

    let mut columns = BTreeMap::new();
    let mut plio_map = BTreeMap::new();
    for (name, plio) in report.plio_map {
        let Some(&(input, width_bits)) = partition_plios.get(name.as_str()) else {
            return Err(CliError::Report(format!(
                "AI Engine mapping report has logical PLIO `{name}`, but the partition does not"
            )));
        };
        let direction = if input { Input } else { Output };
        if plio.direction != direction {
            let description = |d| match d {
                Input => "input (PL→AIE)",
                Output => "output (AIE→PL)",
            };
            return Err(CliError::Report(format!(
                "logical PLIO `{name}` direction mismatch: partition has {}, mapping report has {}",
                description(direction),
                description(plio.direction)
            )));
        }
        if !PLIO_WIDTHS.contains(&width_bits) {
            return Err(CliError::Report(format!(
                "logical PLIO `{name}` has unsupported width {width_bits} bits; expected 32, 64, or 128"
            )));
        }
        // Include both controller ports in the physical budget, but
        // publish only the application's logical streams.
        let channels = u64::from(width_bits.div_ceil(64));
        let (inputs, outputs) = columns.entry(plio.column).or_default();
        match direction {
            Input => *inputs += channels,
            Output => *outputs += channels,
        }
        if pl_control && matches!(name.as_str(), INPUT_PLIO | OUTPUT_PLIO) {
            continue;
        }
        plio_map.insert(
            name,
            AiePlioSection {
                direction,
                column: plio.column,
                width_bits,
                channels,
            },
        );
    }
    check_aie1_channel_limits(columns)?;
    Ok(AieSection {
        tiles_used: report.tiles_used,
        plio_map,
        per_kernel: report.per_kernel,
    })
}

/// AIE1 interface tiles provide 8 PL→AIE and 6 AIE→PL 64-bit channels.
fn check_aie1_channel_limits(columns: BTreeMap<u32, (u64, u64)>) -> Result<()> {
    const INPUT_LIMIT: u64 = 8;
    const OUTPUT_LIMIT: u64 = 6;
    for (column, (input, output)) in columns {
        log::info!(
            "AI Engine interface column {column}: {input}/{INPUT_LIMIT} PL→AIE and {output}/{OUTPUT_LIMIT} AIE→PL 64-bit channels"
        );
        for (count, limit, direction) in [
            (input, INPUT_LIMIT, "PL→AIE (input)"),
            (output, OUTPUT_LIMIT, "AIE→PL (output)"),
        ] {
            if count > limit {
                return Err(CliError::Report(format!(
                    "AI Engine interface column {column} uses {count} {direction} 64-bit channels, exceeding the AIE1 limit of {limit}"
                )));
            }
        }
    }
    Ok(())
}

/// Publish resources in alphabetical order and unannotated totals as {}.
fn serialize_area<'a, S: serde::Serializer>(
    area: impl IntoIterator<Item = &'a Area>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_map(area.into_iter().flat_map(|total| {
        let mut amounts = Resource::ALL.map(|r| (r.name(), r.amount(total)));
        amounts.sort_unstable();
        amounts
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use tapa_ir::{AieStream, SynthTarget, Task, TaskLevel};
    use tapa_xilinx::tools::aie::report::{AieKernelReport, AiePlioReport, AieTile};

    use crate::steps::synth::fixtures::{self, design, timed_task};
    use crate::testutil::task;

    fn area(lut: u64, ff: u64) -> Area {
        Area {
            lut,
            ff,
            ..Area::default()
        }
    }

    fn plio_stream(name: &str, input: bool, width: u32) -> AieStream {
        AieStream {
            name: name.to_string(),
            fifo: name.to_string(),
            words: 1,
            frame: None,
            kind: AieStreamKind::Plio { input, width },
            ring: None,
        }
    }

    /// Three PLIOs share a column with both directions and all channel
    /// counts: 32-bit input (1), 128-bit input (2), and 64-bit output (1).
    fn aie_fixture() -> (AieReport, AiePartition) {
        let report = AieReport {
            tiles_used: 1,
            plio_map: BTreeMap::from([
                (
                    "a_q".to_string(),
                    AiePlioReport {
                        column: 7,
                        direction: PlioDirection::Input,
                    },
                ),
                (
                    "b_q".to_string(),
                    AiePlioReport {
                        column: 7,
                        direction: PlioDirection::Input,
                    },
                ),
                (
                    "c_q".to_string(),
                    AiePlioReport {
                        column: 7,
                        direction: PlioDirection::Output,
                    },
                ),
            ]),
            per_kernel: BTreeMap::from([(
                "tapa_aie_Add_0".to_string(),
                AieKernelReport {
                    tile: AieTile { column: 23, row: 2 },
                    program_bytes: 4096,
                },
            )]),
        };
        let partition = AiePartition {
            kernels: Vec::new(),
            streams: vec![
                plio_stream("a_q", true, 32),
                plio_stream("b_q", true, 128),
                plio_stream("c_q", false, 64),
            ],
            run_forever: false,
            pl_less: false,
        };
        (report, partition)
    }

    #[test]
    fn aie_json_has_widths_and_channels_only_at_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut top = timed_task("Top", 2000, &[("Add", 1)]);
        top.self_area = Some(Area::default());
        let mut design = design([("Top", top), ("Add", timed_task("Add", 2000, &[]))]);
        design.target = tapa_ir::Target::XilinxVitis;
        let (aie_report, partition) = aie_fixture();

        let section = build_aie_section(aie_report, &partition, false).expect("check mapping");
        write_top_report(dir.path(), &design, "", Some(&section)).expect("write AIE report");
        let parsed = fixtures::read_report(dir.path());
        assert_eq!(
            parsed["aie"],
            serde_json::json!({
                "tiles_used": 1,
                "plio_map": {
                    "a_q": {
                        "direction": "input",
                        "column": 7,
                        "width_bits": 32,
                        "channels": 1
                    },
                    "b_q": {
                        "direction": "input",
                        "column": 7,
                        "width_bits": 128,
                        "channels": 2
                    },
                    "c_q": {
                        "direction": "output",
                        "column": 7,
                        "width_bits": 64,
                        "channels": 1
                    }
                },
                "per_kernel": {
                    "tapa_aie_Add_0": {
                        "tile": { "column": 23, "row": 2 },
                        "program_bytes": 4096
                    }
                }
            })
        );
        assert!(parsed["performance"]["critical_path"]["Add"]
            .get("aie")
            .is_none());
        assert!(parsed["area"]["breakdown"]["Add"]["area"]
            .get("aie")
            .is_none());

        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &fs::read_to_string(dir.path().join("report.yaml")).expect("read YAML"),
        )
        .expect("valid report YAML");
        assert_eq!(yaml["aie"]["tiles_used"], 1);
        assert_eq!(yaml["aie"]["plio_map"]["b_q"]["channels"], 2);
    }

    #[test]
    fn aie1_counts_wide_inputs_separately_from_outputs_in_one_column() {
        let (mut report, mut partition) = aie_fixture();
        // The fixture already uses three input channels and one output.
        for (i, width) in [128, 128, 64].into_iter().enumerate() {
            let name = format!("in_{i}");
            partition.streams.push(plio_stream(&name, true, width));
            report.plio_map.insert(name, report.plio_map["a_q"]);
        }
        build_aie_section(report.clone(), &partition, false).expect("eight inputs");
        partition.streams.push(plio_stream("extra", true, 32));
        report
            .plio_map
            .insert("extra".into(), report.plio_map["a_q"]);
        let error = build_aie_section(report, &partition, false).expect_err("ninth input");
        assert!(error.to_string().contains("column 7 uses 9 PL→AIE (input)"));
    }

    #[test]
    fn aie_join_rejects_missing_duplicate_and_mismatched_plios() {
        let (mut report, partition) = aie_fixture();
        report.plio_map.remove("a_q");
        let error = build_aie_section(report, &partition, false).expect_err("missing report PLIO");
        assert!(error.to_string().contains("missing logical PLIO `a_q`"));

        let (report, mut partition) = aie_fixture();
        partition.streams.push(partition.streams[0].clone());
        let error =
            build_aie_section(report, &partition, false).expect_err("duplicate partition PLIO");
        assert!(error.to_string().contains("duplicate logical PLIO `a_q`"));

        let (mut report, partition) = aie_fixture();
        report.plio_map.get_mut("a_q").expect("a_q").direction = PlioDirection::Output;
        let error = build_aie_section(report, &partition, false).expect_err("direction mismatch");
        assert!(error
            .to_string()
            .contains("logical PLIO `a_q` direction mismatch"));
    }

    #[test]
    fn aie1_limits_count_the_controller_on_its_mapped_columns() {
        let (mut report, mut partition) = aie_fixture();
        // Six user outputs fill column 7. The controller normally uses
        // other columns and stays out of the application's PLIO map.
        for i in 1..6 {
            let name = format!("out_{i}");
            partition.streams.push(plio_stream(&name, false, 64));
            report.plio_map.insert(name, report.plio_map["c_q"]);
        }
        report.plio_map.insert(
            INPUT_PLIO.to_string(),
            AiePlioReport {
                column: 6,
                direction: PlioDirection::Input,
            },
        );
        report.plio_map.insert(
            OUTPUT_PLIO.to_string(),
            AiePlioReport {
                column: 44,
                direction: PlioDirection::Output,
            },
        );
        let section =
            build_aie_section(report.clone(), &partition, true).expect("separate columns");
        assert_eq!(section.plio_map.len(), partition.streams.len());
        assert!(!section.plio_map.contains_key(INPUT_PLIO));
        assert!(!section.plio_map.contains_key(OUTPUT_PLIO));

        report.plio_map.get_mut(OUTPUT_PLIO).expect("return").column = 7;
        let error =
            build_aie_section(report, &partition, true).expect_err("seven outputs exceed six");
        let message = error.to_string();
        assert!(message.contains("interface column 7"), "{message}");
        assert!(message.contains("AIE→PL (output)"), "{message}");
        assert!(message.contains("uses 7"), "{message}");
        assert!(message.contains("limit of 6"), "{message}");
    }

    /// `synth: ignore` tasks are skipped by HLS, so they reach the report
    /// with an empty `clock_period` annotation. That must read as zero
    /// instead of failing the whole report.
    #[test]
    fn unsynthesized_task_clock_period_reads_as_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        let custom_rtl = Task {
            synth: SynthTarget::Ignore,
            total_area: Some(area(7, 0)),
            ..task("Custom")
        };
        let design = design([
            ("Top", timed_task("Top", 2500, &[("Custom", 1)])),
            ("Custom", custom_rtl),
        ]);
        write_top_report(dir.path(), &design, "", None)
            .expect("report must not fail on empty clock");
        let parsed = fixtures::read_report(dir.path());

        // The ignored child contributes 0, so the top's own 2.5 wins.
        assert_eq!(parsed["performance"]["clock_period"], "2.5");
        assert_eq!(
            parsed["area"]["breakdown"]["Custom"]["area"]["total"]["LUT"], 7,
            "an unsynthesized task still reports its area"
        );
    }

    #[test]
    fn deep_hierarchy_reports_area_overflow_at_the_outermost_task() {
        const DEPTH: u64 = 4096;
        let mut design = fixtures::vadd_design();
        design.tasks.get_mut(&design.top).unwrap().total_area = Some(area(u64::MAX - DEPTH + 1, 0));
        for i in 1..=DEPTH {
            let child = std::mem::replace(&mut design.top, format!("Level{i}"));
            let parent = Task {
                level: TaskLevel::Upper,
                tasks: BTreeMap::from([(child, fixtures::instances(1))]),
                self_area: Some(area(1, 0)),
                ..task(&design.top)
            };
            design.tasks.insert(design.top.clone(), parent);
        }
        let dir = tempfile::tempdir().unwrap();
        let error = write_top_report(dir.path(), &design, "", None).expect_err("area overflow");
        assert!(matches!(error, CliError::Report(message)
            if message == format!("area overflows while aggregating task `{}`", design.top)));
        assert!(!dir.path().join("report.json").exists());
    }

    #[test]
    fn derives_recursive_metrics_when_total_area_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let measured = |name, clock, own_area, calls| Task {
            self_area: Some(own_area),
            ..timed_task(name, clock, calls)
        };
        let design = design([
            (
                "Top",
                measured("Top", 2000, area(5, 3), &[("Middle", 2), ("Unused", 0)]),
            ),
            ("Unused", timed_task("Unused", 17_890, &[])),
            (
                "Middle",
                measured("Middle", 2500, area(7, 2), &[("Leaf", 3)]),
            ),
            ("Leaf", measured("Leaf", 4000, area(11, 1), &[])),
        ]);
        let timing = write_top_report(dir.path(), &design, "", None).expect("write report");
        assert_eq!(
            timing,
            Some((ClockPeriod::from_picoseconds(4000), "Leaf".to_owned()))
        );
        let parsed = fixtures::read_report(dir.path());

        // Published in canonical nanoseconds: `4`, not the `4.0` a
        // tool happened to print.
        assert_eq!(parsed["performance"]["clock_period"], "4");
        assert_eq!(
            parsed["performance"]["critical_path"]["Middle"]["clock_period"],
            "4"
        );
        assert_eq!(
            parsed["performance"]["critical_path"]["Middle"]["critical_path"]["Leaf"]
                ["clock_period"],
            "4"
        );
        assert_eq!(parsed["area"]["source"], "hls");
        assert_eq!(parsed["area"]["total"]["LUT"], 85);
        assert_eq!(parsed["area"]["total"]["FF"], 13);
        assert_eq!(parsed["area"]["breakdown"]["Middle"]["count"], 2);
        assert_eq!(
            parsed["area"]["breakdown"]["Middle"]["area"]["total"]["LUT"],
            40
        );
        assert_eq!(
            parsed["area"]["breakdown"]["Middle"]["area"]["breakdown"]["Leaf"]["count"],
            3
        );
        assert_eq!(
            parsed["area"]["breakdown"]["Middle"]["area"]["breakdown"]["Leaf"]["area"]["total"]
                ["LUT"],
            11
        );
    }

    #[test]
    fn writes_report_for_upper_top_with_breakdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut top = timed_task("VecAdd", 3330, &[("Add", 2)]);
        top.total_area = Some(area(100, 0));
        let mut add = timed_task("Add", 3330, &[]);
        add.total_area = Some(area(50, 0));
        let mut design = design([("VecAdd", top), ("Add", add)]);
        design.target = tapa_ir::Target::XilinxVitis;
        write_top_report(dir.path(), &design, "", None).expect("write report");
        let yaml = fs::read_to_string(dir.path().join("report.yaml")).expect("read yaml");
        assert!(yaml.contains("name: VecAdd"));
        assert!(yaml.contains("breakdown:"));
        assert!(yaml.contains("Add:"));
        assert!(
            yaml.contains("count: 2"),
            "report missing breakdown count: {yaml}"
        );
        let parsed = fixtures::read_report(dir.path());
        assert_eq!(parsed["name"], "VecAdd");
        assert_eq!(parsed["area"]["source"], "synth"); // total_area populated
        assert_eq!(parsed["performance"]["clock_period"], "3.33");
        assert_eq!(parsed["area"]["breakdown"]["Add"]["count"], 2);
        assert!(
            parsed.get("aie").is_none(),
            "PL-only report has no AIE block"
        );
        assert!(!yaml.contains("\naie:"), "PL-only YAML has no AIE block");
    }

    #[test]
    fn override_schema_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let design = design([("T", timed_task("T", 3330, &[]))]);
        write_top_report(dir.path(), &design, "9.9.9-override", None).expect("write");
        let parsed = fixtures::read_report(dir.path());
        assert_eq!(parsed["schema"], "9.9.9-override");
        assert_eq!(parsed["area"]["source"], "hls"); // empty total_area
    }
}
