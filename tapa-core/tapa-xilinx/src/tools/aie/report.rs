//! Mapping and program-memory reports from an `aiecompiler` graph build.
//!
//! `compiler_report.json` is used instead of the mapping-analysis text: it
//! carries the same placements as numbers and directly associates PLIO
//! logical names and directions with block instance IDs. Program sizes come
//! from each tile's Chess linker map, whose PM section declares 8-bit units.

use std::collections::BTreeMap;

use camino::Utf8Path;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
pub use tapa_ir::aie::package::AieTile;
use tapa_ir::{AieKernel, AiePartition};

use crate::error::{Result, XilinxError};

/// The AI Engine resources assigned to a compiled graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AieReport {
    /// Number of distinct core tiles used by AIE kernels.
    pub tiles_used: usize,
    /// Logical PLIO name → its interface placement, ordered by name.
    pub plio_map: BTreeMap<String, AiePlioReport>,
    /// ADF kernel function name → its placement and memory use, ordered by
    /// name.
    pub per_kernel: BTreeMap<String, AieKernelReport>,
}

/// A PLIO's interface placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AiePlioReport {
    pub direction: PlioDirection,
    /// Interface column (`IO(column)`).
    pub column: u32,
    /// Physical width in bits. Synthesis supplies the partition width
    /// when a compiler omits `dataWidth`.
    #[serde(flatten, serialize_with = "serialize_width")]
    pub width_bits: Option<u32>,
}

/// Number of 64-bit channels occupied by a PLIO of this width on AIE1.
pub fn plio_channels(width: u32) -> u32 {
    width.div_ceil(64)
}

fn serialize_width<'a, S: serde::Serializer>(
    bits: impl IntoIterator<Item = &'a u32>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_map(
        bits.into_iter()
            .flat_map(|&width| [("width_bits", width), ("channels", plio_channels(width))]),
    )
}

/// PLIO direction from the graph's perspective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlioDirection {
    /// PL → AIE (`pl2aie` in the compiler report).
    Input,
    /// AIE → PL (`aie2pl` in the compiler report).
    Output,
}

/// An AIE kernel instance's placement and memory use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AieKernelReport {
    pub tile: AieTile,
    /// Used program memory in bytes, from the `Used` count in this tile's
    /// 8-bit-wide PM linker-map section.
    pub program_bytes: u64,
}

/// Check that every kernel was mapped and each requested location was
/// honoured. ADF has no tile mapping for x86 simulation.
pub fn read_mapping(job: &super::AieCompileJob, partition: &AiePartition) -> Result<AieReport> {
    // Keep the controller in the mapping until synth checks the physical
    // channels. Each of its ports occupies one channel on its own column.
    let report = read_report_with_control(&job.graph_dir, false)?;
    for kernel in &partition.kernels {
        report.kernel_tile(partition.run_forever, kernel)?;
    }
    Ok(report)
}

impl AieReport {
    pub(super) fn kernel_tile(&self, run_forever: bool, kernel: &AieKernel) -> Result<AieTile> {
        let function = super::graph::kernel_function(run_forever, kernel);
        let actual = self
            .per_kernel
            .get(&function)
            .ok_or_else(|| {
                XilinxError::AieGraph(format!("no placement reported for `{function}`"))
            })?
            .tile;
        if let Some(pin) = kernel.location.filter(|pin| *pin != actual) {
            return Err(XilinxError::AieGraph(format!(
                "`{function}` was assigned tile ({}, {}) but the compiler reported ({}, {})",
                pin.column, pin.row, actual.column, actual.row
            )));
        }
        Ok(actual)
    }
}

/// Read a graph report, excluding the reserved PL-control PLIOs (`tapa_ctrl`
/// and its return `tapa_ctrl_ret`) when present.
pub fn read_report_with_control(graph_dir: &Utf8Path, exclude_control: bool) -> Result<AieReport> {
    let (compiler, invalid) = read_report(graph_dir, "compiler_report.json", None)?;
    let (plio_map, kernels) = parse_compiler(compiler, exclude_control).map_err(invalid)?;

    let mut per_kernel = BTreeMap::new();
    for (name, tile) in kernels {
        let dir = format!("{}_{}", tile.column, tile.row);
        let pm_path = graph_dir.join(format!("Work/aie/{dir}/Release/{dir}.map"));
        let pm_text = read_text(&pm_path)?;
        let program_bytes =
            parse_program_size(&pm_text).map_err(|detail| XilinxError::AieReportParse {
                path: pm_path,
                detail,
            })?;
        per_kernel.insert(
            name,
            AieKernelReport {
                tile,
                program_bytes,
            },
        );
    }
    Ok(AieReport {
        tiles_used: per_kernel.len(),
        plio_map,
        per_kernel,
    })
}

/// Read a vendor report and keep its path with its validation errors.
/// A graph without buffers may omit the DMA and lock reports.
pub(super) fn read_report<T: DeserializeOwned>(
    graph_dir: &Utf8Path,
    name: &str,
    missing: Option<T>,
) -> Result<(T, impl Fn(String) -> XilinxError)> {
    let path = graph_dir.join("Work/reports").join(name);
    let report = match (read_text(&path), missing) {
        (Err(XilinxError::AieReportIo { source, .. }), Some(empty))
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            empty
        }
        (text, _) => serde_json::from_str(&text?).map_err(|source| XilinxError::AieReportJson {
            path: path.clone(),
            source,
        })?,
    };
    Ok((report, move |detail| XilinxError::AieReportParse {
        path: path.clone(),
        detail,
    }))
}

fn read_text(path: &Utf8Path) -> Result<String> {
    fs_err::read_to_string(path).map_err(|source| XilinxError::AieReportIo {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompilerReport {
    #[serde(deserialize_with = "tapa_ir::named_map")]
    block_types: BTreeMap<String, BlockType>,
    #[serde(deserialize_with = "tapa_ir::named_map")]
    block_instances: BTreeMap<String, BlockInstance>,
    mapping: Mapping,
}

#[derive(Deserialize)]
struct BlockType {
    #[serde(rename = "type")]
    kind: Box<str>,
    function: Option<Box<str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlockInstance {
    block_type: Box<str>,
    logical_name: Option<Box<str>>,
    // The block type determines whether this describes a PLIO.
    #[serde(default, deserialize_with = "read_width")]
    data_width: Option<serde_json::Result<u32>>,
    fabric: Option<Box<str>>,
}

fn read_width<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<serde_json::Result<u32>>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(de)?.map(serde_json::from_value))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mapping {
    #[serde(deserialize_with = "tapa_ir::named_map")]
    block_instance_mapping: BTreeMap<String, BlockMapping>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlockMapping {
    core_info: Option<AieTile>,
    plio_info: Option<PlioInfo>,
}

#[derive(Deserialize)]
struct PlioInfo {
    column: u32,
    direction: Box<str>,
}

type CompilerPieces = (BTreeMap<String, AiePlioReport>, BTreeMap<String, AieTile>);

fn parse_compiler(
    report: CompilerReport,
    exclude_control: bool,
) -> std::result::Result<CompilerPieces, String> {
    let mut kernel_tiles = BTreeMap::new();
    let mut kernels = BTreeMap::new();
    let mut plios = BTreeMap::new();
    for (id, instance) in report.block_instances {
        let block_type = report
            .block_types
            .get(instance.block_type.as_ref())
            .ok_or_else(|| {
                format!(
                    "block instance `{id}` refers to missing block type `{}`",
                    instance.block_type
                )
            })?;
        let mapping = |kind: &str| {
            report
                .mapping
                .block_instance_mapping
                .get(&id)
                .ok_or_else(|| format!("no blockInstanceMapping for {kind} instance `{id}`"))
        };
        match block_type.kind.as_ref() {
            "function" => {
                match instance.fabric.as_deref() {
                    Some("me") => {}
                    Some("fpga") => continue,
                    fabric => {
                        return Err(format!(
                            "function instance `{id}` has unknown or missing fabric `{fabric:?}`"
                        ))
                    }
                }
                let name = required_name(block_type.function.as_deref(), "function", &id)?;
                let tile = mapping("kernel")?
                    .core_info
                    .ok_or_else(|| format!("no coreInfo for kernel instance `{id}` (`{name}`)"))?;
                if let Some(previous) = kernel_tiles.insert(tile, name) {
                    return Err(format!(
                        "kernels `{previous}` and `{name}` share CR({},{}); per-kernel program \
                         memory is ambiguous",
                        tile.column, tile.row
                    ));
                }
                if kernels.insert(name.to_owned(), tile).is_some() {
                    return Err(format!("duplicate ADF kernel function name `{name}`"));
                }
            }
            "plio" => {
                let name = required_name(instance.logical_name.as_deref(), "logicalName", &id)?;
                if exclude_control
                    && matches!(
                        name,
                        super::pl_control::INPUT_PLIO | super::pl_control::OUTPUT_PLIO
                    )
                {
                    continue;
                }
                let info = mapping("PLIO")?
                    .plio_info
                    .as_ref()
                    .ok_or_else(|| format!("no plioInfo for PLIO instance `{id}` (`{name}`)"))?;
                let direction = match info.direction.as_ref() {
                    "pl2aie" => PlioDirection::Input,
                    "aie2pl" => PlioDirection::Output,
                    direction => {
                        return Err(format!("PLIO `{name}` has unknown direction `{direction}`"))
                    }
                };
                let plio = AiePlioReport {
                    column: info.column,
                    direction,
                    width_bits: instance
                        .data_width
                        .transpose()
                        .map_err(|_| format!("PLIO `{name}` has an invalid dataWidth"))?,
                };
                if plios.insert(name.to_owned(), plio).is_some() {
                    return Err(format!("duplicate logical PLIO name `{name}`"));
                }
            }
            _ => {}
        }
    }
    Ok((plios, kernels))
}

fn required_name<'a>(
    name: Option<&'a str>,
    field: &str,
    id: &str,
) -> std::result::Result<&'a str, String> {
    name.filter(|n| !n.is_empty())
        .ok_or_else(|| format!("block instance `{id}` has no non-empty {field}"))
}

fn parse_program_size(text: &str) -> std::result::Result<u64, String> {
    const PM: &str = "Memory map for memory 'PM':";
    let mut lines = text.lines().map(str::trim);
    if !lines.any(|line| line == PM) {
        return Err("missing PM memory map".into());
    }
    let mut byte_units = false;
    let mut used = None;
    while let Some(line) = lines.next() {
        if line.starts_with("Memory map for memory '")
            || line.starts_with("Section summary for memory '")
        {
            if line == PM || lines.any(|line| line == PM) {
                return Err("duplicate PM memory map".into());
            }
            break;
        }
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next()) {
            (Some("Width"), Some("=")) => {
                if !fields.eq(["8", "bits"]) {
                    return Err(format!("PM width is not 8 bits: `{line}`"));
                }
                byte_units = true;
            }
            (Some("Used"), Some("=")) => {
                if used.is_some() {
                    return Err("duplicate Used count in PM memory map".into());
                }
                let (Some(value), None) = (fields.next(), fields.next()) else {
                    return Err(format!("invalid PM Used count: `{line}`"));
                };
                used = Some(
                    value
                        .parse::<u64>()
                        .map_err(|error| format!("invalid PM Used count `{value}`: {error}"))?,
                );
            }
            _ => {}
        }
    }
    if !byte_units {
        return Err("PM memory map does not declare its 8-bit units".into());
    }
    used.ok_or_else(|| "PM memory map has no Used count".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const COMPILER: &str = r#"{
      "blockTypes": {
        "z": {"type": "function", "function": "tapa_aie_Z_0"},
        "a": {"type": "function", "function": "tapa_aie_Add_0"},
        "in": {"type": "plio"},
        "out": {"type": "plio"},
        "ps": {"type": "function", "function": "ps_main"}
      },
      "blockInstances": {
        "i9": {"blockType": "z", "fabric": "me"},
        "i8": {"blockType": "out", "logicalName": "c_q"},
        "i0": {"blockType": "a", "fabric": "me"},
        "i7": {"blockType": "in", "logicalName": "a_q", "dataWidth": 128},
        "ps_i10": {"blockType": "ps", "fabric": "fpga"}
      },
      "mapping": {"blockInstanceMapping": {
        "i9": {"coreInfo": {"column": 25, "row": 1}},
        "i8": {"plioInfo": {"column": 24, "direction": "aie2pl"}},
        "i0": {"coreInfo": {"column": 23, "row": 0}},
        "i7": {"plioInfo": {"column": 26, "direction": "pl2aie"}}
      }}
    }"#;

    pub fn linker_map(program_bytes: u64) -> String {
        format!(
            "Memory map for memory 'DM_bankA':\n  Width = 8 bits\n  Used = 36\n\n\
             Memory map for memory 'PM':\n  Size = 16384\n  Width = 8 bits\n  \
             Used = {program_bytes}\n\nSection summary for memory 'PM':\n"
        )
    }

    pub fn write_reports(compiler: &str, maps: &[(&str, &str)]) -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("temporary graph directory");
        let reports = temp.path().join("Work/reports");
        fs_err::create_dir_all(&reports).expect("report directory");
        fs_err::write(reports.join("compiler_report.json"), compiler).expect("compiler report");
        for (tile, map) in maps {
            let release = temp.path().join("Work/aie").join(tile).join("Release");
            fs_err::create_dir_all(&release).expect("tile release directory");
            fs_err::write(release.join(format!("{tile}.map")), map)
                .expect("program-memory linker map");
        }
        temp
    }

    pub fn graph_dir(temp: &tempfile::TempDir) -> &Utf8Path {
        Utf8Path::from_path(temp.path()).expect("UTF-8 temporary path")
    }

    #[test]
    fn report_associates_names_tiles_directions_and_bytes_deterministically() {
        let temp = write_reports(
            COMPILER,
            &[("25_1", &linker_map(11668)), ("23_0", &linker_map(0))],
        );
        let report = read_report_with_control(graph_dir(&temp), false).expect("parse report");
        assert_eq!(report.tiles_used, 2, "two distinct core tiles");
        assert_eq!(
            report
                .plio_map
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a_q", "c_q"],
            "logical PLIO names are sorted"
        );
        assert_eq!(
            report.plio_map["a_q"],
            AiePlioReport {
                column: 26,
                direction: PlioDirection::Input,
                width_bits: Some(128),
            }
        );
        assert_eq!(
            report.plio_map["c_q"],
            AiePlioReport {
                column: 24,
                direction: PlioDirection::Output,
                width_bits: None,
            }
        );
        assert_eq!(
            report
                .per_kernel
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["tapa_aie_Add_0", "tapa_aie_Z_0"],
            "kernel names are sorted independently of instance IDs"
        );
        assert_eq!(
            report.per_kernel["tapa_aie_Add_0"],
            AieKernelReport {
                tile: AieTile { column: 23, row: 0 },
                program_bytes: 0,
            },
            "an explicit zero program size is preserved"
        );
        assert_eq!(
            report.per_kernel["tapa_aie_Z_0"].tile,
            AieTile { column: 25, row: 1 }
        );
        assert_eq!(report.per_kernel["tapa_aie_Z_0"].program_bytes, 11668);
    }

    #[test]
    fn pl_control_report_excludes_only_its_reserved_plios() {
        let compiler = COMPILER
            .replace(
                "\"ps_i10\"",
                "\"ctrl\": {\"blockType\": \"in\", \"logicalName\": \"tapa_ctrl\"},\n        \
                 \"ret\": {\"blockType\": \"out\", \"logicalName\": \"tapa_ctrl_ret\"},\n        \
                 \"ps_i10\"",
            )
            .replace(
                "\"i7\": {\"plioInfo\": {\"column\": 26, \"direction\": \"pl2aie\"}}",
                "\"i7\": {\"plioInfo\": {\"column\": 26, \"direction\": \"pl2aie\"}},\n        \
                 \"ctrl\": {\"plioInfo\": {\"column\": 6, \"direction\": \"pl2aie\"}},\n        \
                 \"ret\": {\"plioInfo\": {\"column\": 6, \"direction\": \"aie2pl\"}}",
            );
        let temp = write_reports(
            &compiler,
            &[("25_1", &linker_map(11668)), ("23_0", &linker_map(0))],
        );
        let report = read_report_with_control(graph_dir(&temp), true).expect("control report");
        assert_eq!(
            report.plio_map.keys().collect::<Vec<_>>(),
            ["a_q", "c_q"],
            "the control PLIOs are TAPA's, not the design's"
        );
        let native = read_report_with_control(graph_dir(&temp), false).expect("native report");
        assert!(native.plio_map.contains_key("tapa_ctrl"));
        assert!(native.plio_map.contains_key("tapa_ctrl_ret"));
    }

    #[test]
    fn program_bytes_belong_to_one_pm_map() {
        let pm = linker_map(73);
        for bad in [
            format!("{pm}{}", linker_map(41)),
            format!("{}Used = 41\n", pm.replace("Used = 73", "")),
            pm.replace("Used = 73", "Used = 41 extra\nUsed = 73"),
        ] {
            parse_program_size(&bad).expect_err("ambiguous or missing PM size");
        }
    }

    #[test]
    fn missing_and_malformed_reports_have_typed_path_aware_errors() {
        let temp = tempfile::tempdir().expect("temporary graph directory");
        let error =
            read_report_with_control(graph_dir(&temp), false).expect_err("missing compiler report");
        match error {
            XilinxError::AieReportIo { path, .. } => {
                assert!(
                    path.ends_with("Work/reports/compiler_report.json"),
                    "{path}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }

        let temp = write_reports(
            COMPILER,
            &[
                ("25_1", &linker_map(11668).replace("8 bits", "16 bits")),
                ("23_0", &linker_map(0)),
            ],
        );
        let error = read_report_with_control(graph_dir(&temp), false)
            .expect_err("wrong program-memory units");
        match error {
            XilinxError::AieReportParse { path, detail } => {
                assert!(path.ends_with("Work/aie/25_1/Release/25_1.map"), "{path}");
                assert!(detail.contains("not 8 bits"), "{detail}");
            }
            other => panic!("unexpected error: {other}"),
        }

        let duplicate = COMPILER.replace(
            r#""blockInstanceMapping": {"#,
            r#""blockInstanceMapping": {"i\u0039": {"coreInfo": {"column": 23, "row": 0}},"#,
        );
        for compiler in ["{not JSON", &duplicate] {
            let temp = write_reports(compiler, &[]);
            let error = read_report_with_control(graph_dir(&temp), false)
                .expect_err("invalid compiler report");
            assert!(matches!(
                error,
                XilinxError::AieReportJson { path, .. }
                    if path.ends_with("Work/reports/compiler_report.json")
            ));
        }
    }
}
