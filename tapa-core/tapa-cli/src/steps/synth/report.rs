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
    /// Published as decimal nanoseconds; the schema is a document, so the
    /// reading stays the text a user recognizes.
    #[serde(serialize_with = "serialize_nanoseconds", rename = "clock_period")]
    clock: ClockPeriod,
    #[serde(skip_serializing_if = "Option::is_none")]
    critical_path: Option<BTreeMap<&'a str, &'a Self>>,
}

fn serialize_nanoseconds<S: serde::Serializer>(
    clock: impl std::fmt::Display,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(&clock)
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

/// Write `<work_dir>/report.{json,yaml}` for the design's top task.
/// `override_schema` (mirrors `--override-report-schema-version`) wins
/// over the baked `VERSION` constant when non-empty.
pub(super) fn write_top_report(
    work_dir: &Path,
    design: &Design,
    override_schema: &str,
    aie: Option<&AieSection>,
) -> Result<()> {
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
    let reports =
        design.try_summarize_hierarchy([design.top.as_str()], |name, task, children| {
            let slot = slots.next().expect("at most one summary per definition");
            Ok::<&TaskReport<'_>, CliError>(slot.insert(task_report(name, task, children)))
        })?;
    let (performance, area) = reports
        .get(design.top.as_str())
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

    let json_path = work_dir.join("report.json");
    let json_str = serde_json::to_string_pretty(&report)
        .map_err(|e| CliError::Report(format!("cannot serialize report.json: {e}")))?;
    fs::write(&json_path, json_str)?;

    let yaml_path = work_dir.join("report.yaml");
    let yaml_str = serde_yaml::to_string(&report)
        .map_err(|e| CliError::Report(format!("cannot serialize report.yaml: {e}")))?;
    fs::write(&yaml_path, yaml_str)?;
    Ok(())
}

/// An upper task reports the slowest clock in its subtree and counts each
/// child's effective area once per call. Keep errors with their definition
/// so only active upper-task calls propagate them, in report order.
type TaskReport<'a> = std::result::Result<(Performance<'a>, AreaSection<'a>), String>;

fn task_report<'a>(
    task_name: &str,
    task: &'a tapa_ir::Task,
    children: &BTreeMap<&'a str, &'a TaskReport<'a>>,
) -> TaskReport<'a> {
    let upper = task.level == TaskLevel::Upper;
    let mut clock = task.clock_period.unwrap_or(ClockPeriod::ZERO);
    let mut critical_path = BTreeMap::new();
    let mut breakdown = BTreeMap::new();
    if upper {
        for (name, calls) in &task.tasks {
            // Empty groups and externally provided children contribute no report.
            let Some(child) = children.get(name.as_str()).filter(|_| !calls.is_empty()) else {
                continue;
            };
            let (performance, area) = child.as_ref().map_err(Clone::clone)?;
            if performance.clock > clock {
                critical_path.clear();
                clock = performance.clock;
            }
            if performance.clock == clock {
                critical_path.insert(name.as_str(), performance);
            }
            let count = calls.len();
            breakdown.insert(name.as_str(), BreakdownEntry { count, area });
        }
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
            clock,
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
        plio_map.insert(
            name,
            AiePlioSection {
                direction,
                column: plio.column,
                width_bits,
                channels: u64::from(width_bits.div_ceil(64)),
            },
        );
    }
    let mut section = AieSection {
        tiles_used: report.tiles_used,
        plio_map,
        per_kernel: report.per_kernel,
    };
    check_aie1_channel_limits(&section)?;
    // Keep the public map keyed by the design's logical ports.
    if pl_control {
        section.plio_map.remove(INPUT_PLIO);
        section.plio_map.remove(OUTPUT_PLIO);
    }
    Ok(section)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Aie1ChannelUsage {
    input: u64,
    output: u64,
}

/// Aggregate 64-bit interface channels by column, in deterministic column
/// order. A 128-bit PLIO occupies two channels.
fn aie1_channel_usage(section: &AieSection) -> BTreeMap<u32, Aie1ChannelUsage> {
    let mut columns = BTreeMap::new();
    for plio in section.plio_map.values() {
        let usage: &mut Aie1ChannelUsage = columns.entry(plio.column).or_default();
        match plio.direction {
            PlioDirection::Input => usage.input += plio.channels,
            PlioDirection::Output => usage.output += plio.channels,
        }
    }
    columns
}

/// AIE1 interface tiles provide 8 PL→AIE and 6 AIE→PL 64-bit channels.
fn check_aie1_channel_limits(section: &AieSection) -> Result<()> {
    const INPUT_LIMIT: u64 = 8;
    const OUTPUT_LIMIT: u64 = 6;
    for (column, Aie1ChannelUsage { input, output }) in aie1_channel_usage(section) {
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
    area.into_iter()
        .flat_map(|a| Resource::ALL.map(|r| (r.name(), r.amount(a))))
        .collect::<BTreeMap<_, _>>()
        .serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::BTreeMap;

    use tapa_ir::{AieStream, SynthTarget, Task, TaskInstance, TaskLevel};
    use tapa_xilinx::tools::aie::report::{AieKernelReport, AiePlioReport, AieTile};

    use crate::steps::synth::fixtures;
    use crate::testutil::task;

    fn leaf(name: &str, clock: Option<ClockPeriod>, area: Option<tapa_ir::Area>) -> Task {
        Task {
            total_area: area,
            clock_period: clock,
            ..task(name)
        }
    }

    fn derived_task(
        name: &str,
        clock: Option<ClockPeriod>,
        self_area: tapa_ir::Area,
        tasks: BTreeMap<String, Vec<TaskInstance>>,
    ) -> Task {
        Task {
            level: if tasks.is_empty() {
                TaskLevel::Lower
            } else {
                TaskLevel::Upper
            },
            tasks,
            self_area: Some(self_area),
            clock_period: clock,
            ..task(name)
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
        let design = Design {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: tapa_ir::Target::XilinxVitis,
            tasks: BTreeMap::from([
                (
                    "Top".to_string(),
                    derived_task(
                        "Top",
                        Some(ClockPeriod::from_picoseconds(2000)),
                        tapa_ir::Area::default(),
                        BTreeMap::from([("Add".to_string(), fixtures::instances(1))]),
                    ),
                ),
                (
                    "Add".to_string(),
                    leaf("Add", Some(ClockPeriod::from_picoseconds(2000)), None),
                ),
            ]),
            cflags: Vec::new(),
        };
        let (aie_report, partition) = aie_fixture();

        let section = build_aie_section(aie_report, &partition, false).expect("check mapping");
        write_top_report(dir.path(), &design, "", Some(&section)).expect("write AIE report");
        let parsed: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("report.json")).expect("read report"),
        )
        .expect("valid report JSON");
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
    fn plio_width_join_and_mixed_column_accounting_use_64_bit_channels() {
        let (report, partition) = aie_fixture();
        let section = build_aie_section(report, &partition, false).expect("join PLIOs");
        assert_eq!(section.plio_map["a_q"].width_bits, 32);
        assert_eq!(section.plio_map["a_q"].channels, 1);
        assert_eq!(section.plio_map["b_q"].width_bits, 128);
        assert_eq!(section.plio_map["b_q"].channels, 2);
        assert_eq!(section.plio_map["c_q"].width_bits, 64);
        assert_eq!(section.plio_map["c_q"].channels, 1);
        assert_eq!(
            aie1_channel_usage(&section),
            BTreeMap::from([(
                7,
                Aie1ChannelUsage {
                    input: 3,
                    output: 1,
                },
            )])
        );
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
        let mut custom_rtl = leaf(
            "Custom",
            None,
            Some(tapa_ir::Area {
                lut: 7,
                ..tapa_ir::Area::default()
            }),
        );
        custom_rtl.synth = SynthTarget::Ignore;
        let tasks = BTreeMap::from([
            ("Custom".to_string(), custom_rtl),
            (
                "Top".to_string(),
                Task {
                    level: TaskLevel::Upper,
                    tasks: BTreeMap::from([("Custom".to_string(), fixtures::instances(1))]),
                    clock_period: Some(ClockPeriod::from_picoseconds(2500)),
                    ..task("Top")
                },
            ),
        ]);
        let design = Design {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: tapa_ir::Target::XilinxHls,
            tasks,
            cflags: Vec::new(),
        };

        write_top_report(dir.path(), &design, "", None)
            .expect("report must not fail on empty clock");
        let parsed: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("report.json")).expect("read report"),
        )
        .expect("valid report json");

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
        let area = |lut| Area {
            lut,
            ..Area::default()
        };
        design.tasks.get_mut(&design.top).unwrap().total_area = Some(area(u64::MAX - DEPTH + 1));
        for i in 1..=DEPTH {
            let child = std::mem::replace(&mut design.top, format!("Level{i}"));
            let calls = BTreeMap::from([(child, fixtures::instances(1))]);
            let task = derived_task(&design.top, None, area(1), calls);
            design.tasks.insert(design.top.clone(), task);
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
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "Leaf".to_string(),
            derived_task(
                "Leaf",
                Some(ClockPeriod::from_picoseconds(4000)),
                tapa_ir::Area {
                    lut: 11,
                    ff: 1,
                    ..tapa_ir::Area::default()
                },
                BTreeMap::new(),
            ),
        );
        tasks.insert(
            "Middle".to_string(),
            derived_task(
                "Middle",
                Some(ClockPeriod::from_picoseconds(2500)),
                tapa_ir::Area {
                    lut: 7,
                    ff: 2,
                    ..tapa_ir::Area::default()
                },
                BTreeMap::from([("Leaf".to_string(), fixtures::instances(3))]),
            ),
        );
        tasks.insert(
            "Top".to_string(),
            derived_task(
                "Top",
                Some(ClockPeriod::from_picoseconds(2000)),
                tapa_ir::Area {
                    lut: 5,
                    ff: 3,
                    ..tapa_ir::Area::default()
                },
                BTreeMap::from([("Middle".to_string(), fixtures::instances(2))]),
            ),
        );
        let design = Design {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: tapa_ir::Target::XilinxHls,
            tasks,
            cflags: Vec::new(),
        };

        write_top_report(dir.path(), &design, "", None).expect("write report");
        let parsed: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("report.json")).expect("read report"),
        )
        .expect("valid report json");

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
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "VecAdd".to_string(),
            Task {
                level: TaskLevel::Upper,
                tasks: BTreeMap::from([("Add".to_string(), fixtures::instances(2))]),
                total_area: Some(tapa_ir::Area {
                    lut: 100,
                    ..tapa_ir::Area::default()
                }),
                clock_period: Some(ClockPeriod::from_picoseconds(3330)),
                ..task("VecAdd")
            },
        );
        tasks.insert(
            "Add".to_string(),
            leaf(
                "Add",
                Some(ClockPeriod::from_picoseconds(3330)),
                Some(tapa_ir::Area {
                    lut: 50,
                    ..tapa_ir::Area::default()
                }),
            ),
        );
        let design = Design {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "VecAdd".to_string(),
            target: tapa_ir::Target::XilinxVitis,
            tasks,
            cflags: Vec::new(),
        };
        write_top_report(dir.path(), &design, "", None).expect("write report");
        let yaml = fs::read_to_string(dir.path().join("report.yaml")).expect("read yaml");
        assert!(yaml.contains("name: VecAdd"));
        assert!(yaml.contains("breakdown:"));
        assert!(yaml.contains("Add:"));
        assert!(
            yaml.contains("count: 2"),
            "report missing breakdown count: {yaml}"
        );
        let json_str = fs::read_to_string(dir.path().join("report.json")).expect("read json");
        let parsed: Value = serde_json::from_str(&json_str).expect("valid json");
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
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "T".to_string(),
            leaf("T", Some(ClockPeriod::from_picoseconds(3330)), None),
        );
        let design = Design {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "T".to_string(),
            target: tapa_ir::Target::XilinxHls,
            tasks,
            cflags: Vec::new(),
        };
        write_top_report(dir.path(), &design, "9.9.9-override", None).expect("write");
        let parsed: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("report.json")).expect("read"),
        )
        .expect("json");
        assert_eq!(parsed["schema"], "9.9.9-override");
        assert_eq!(parsed["area"]["source"], "hls"); // empty total_area
    }
}
