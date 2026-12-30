//! xclbin-binary concerns.
//!
//! Finding the metadata XML inside the container, reading the platform
//! VBNV out of its header, and the AI Engine graph its `AIE_METADATA`
//! section describes. The XML itself is parsed by
//! [`frt_cosim::metadata::kernel_xml`], shared with the cosim runtime.

use crate::error::{FrtError, Result};
use std::collections::HashMap;
use std::ffi::CString;
pub use tapa_ir::aie::package::AieTile;
use tapa_ir::aie::package::{graph_instance, TopArguments};

pub fn extract_embedded_xml(xclbin: &[u8]) -> Result<&str> {
    const MAGIC: &[u8; 8] = b"xclbin2\0";
    const EMBEDDED_METADATA: u32 = 2;

    if !xclbin.starts_with(MAGIC) {
        return Err(FrtError::MetadataParse("not an xclbin2 file".into()));
    }
    let xml = text_section(xclbin, EMBEDDED_METADATA).ok_or_else(|| {
        FrtError::MetadataParse("EMBEDDED_METADATA section not found in xclbin".into())
    })?;
    let text = std::str::from_utf8(xml).map_err(|error| {
        FrtError::MetadataParse(format!("EMBEDDED_METADATA is not UTF-8: {error}"))
    })?;
    if !text.contains("<kernel") {
        return Err(FrtError::MetadataParse(
            "EMBEDDED_METADATA contains no kernel".into(),
        ));
    }
    Ok(text)
}

/// Extract the platform VBNV string from the xclbin2 binary header.
///
/// `axlf_top->m_header.m_platformVBNV` is a 64-byte null-terminated string
/// at offset 352 and contains the full platform identifier (for example,
/// `xilinx_u250_gen3x16_xdma_4_1_202210_1`). The XML `<platform name="...">`
/// attribute may carry a shorter value in some xclbin versions.
pub fn extract_platform_vbnv(xclbin: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(before_nul(xclbin.get(352..416)?))
        .ok()?
        .trim();
    let valid = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    (!name.is_empty() && valid).then_some(name)
}

/// What an xclbin runs on, from `m_mode` in its `axlf` header (byte 332):
/// `XCLBIN_HW_EMU` (4) and `XCLBIN_HW_EMU_PR` (6) are hardware emulation,
/// `XCLBIN_SW_EMU` (5) software emulation, anything else hardware.
pub fn xclbin_target(xclbin: &[u8]) -> frt_cosim::metadata::kernel_xml::XclbinTarget {
    use frt_cosim::metadata::kernel_xml::XclbinTarget;
    const MODE_OFFSET: usize = 332;
    match xclbin.get(MODE_OFFSET..MODE_OFFSET + 2) {
        Some([4 | 6, 0]) => XclbinTarget::HwEmu,
        Some([5, 0]) => XclbinTarget::SwEmu,
        _ => XclbinTarget::Flat,
    }
}

fn before_nul(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == 0).next().unwrap_or_default()
}

/// Text in the first section of `kind` in an xclbin's table of contents.
/// `m_numSections` sits at byte 448 of the `axlf` header and the 40-byte
/// `axlf_section_header`s follow it at byte 456.
fn text_section(xclbin: &[u8], kind: u32) -> Option<&[u8]> {
    let count = u32::from_le_bytes(xclbin.get(448..452)?.try_into().ok()?);
    let read_size = |word: &[u8]| usize::try_from(u64::from_le_bytes(word.try_into().ok()?)).ok();
    let (headers, _) = xclbin.get(456..)?.as_chunks::<40>();
    headers
        .iter()
        .take(usize::try_from(count).ok()?)
        .filter(|header| header[..4] == kind.to_le_bytes())
        .find_map(|header| {
            let offset = read_size(&header[24..32])?;
            let size = read_size(&header[32..])?;
            xclbin.get(offset..)?.get(..size).map(before_nul)
        })
}

/// `USER_METADATA`, where `tapa link` records the arguments of a top on
/// the AI Engine.
const USER_METADATA: u32 = 16;

/// The arguments of a top on the AI Engine, when the xclbin is one.
pub fn parse_aie_top_arguments(xclbin: &[u8]) -> Result<Option<TopArguments>> {
    let Some(text) = text_section(xclbin, USER_METADATA) else {
        return Ok(None);
    };
    serde_json::from_slice(text)
        .map(Some)
        .map_err(|e| FrtError::MetadataParse(format!("USER_METADATA is not TAPA's: {e}")))
}

/// `AIE_METADATA`: the AI Engine control configuration `aiecompiler` wrote.
const AIE_METADATA: u32 = 25;

/// The AI Engine graph `tapa synth` generated, as the xclbin records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieGraph {
    pub run_forever: bool,
    /// The tiles of the graph's kernels.
    pub cores: Vec<AieTile>,
    /// Each kernel's iteration count: its tile and its address there.
    pub iterations: Vec<(AieTile, u32)>,
    pub rtps: Vec<AieRtp>,
    /// The kernels' drain flags (`<graph>.drain_<kernel>`), which a graph
    /// writing a GMIO has (see `tapa-xilinx`'s graph).
    pub drains: Vec<CString>,
}

impl AieGraph {
    pub fn name(&self) -> &'static str {
        graph_instance(self.run_forever)
    }
}

/// A runtime parameter carrying one scalar argument of the PL kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AieRtp {
    /// The hierarchical name XRT updates it by, `<graph>.rtp_<arg>_...`.
    pub alias: CString,
    /// The PL kernel argument whose value it carries.
    pub arg: u32,
    /// ADF scalar width in bytes, checked on input.
    pub bytes: u32,
    /// The tile holding its buffer.
    pub tile: AieTile,
    pub ping_address: u32,
    pub pong_address: u32,
}

/// XRT scalar arguments and graph parameters use at most one little-endian
/// word per argument ID. Each parameter borrows its own low bytes.
pub(super) type Scalars = HashMap<u32, [u8; 8]>;

impl std::fmt::Display for AieRtp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.alias.to_string_lossy())
    }
}

impl AieRtp {
    /// The bytes this parameter programs: the scalar bound to its kernel
    /// argument, zero-padded to `bytes`. A missing binding means the
    /// parameter names an argument that is not a scalar.
    pub fn scalar_value<'a>(&self, values: &'a Scalars) -> Result<&'a [u8]> {
        let scalar = values.get(&self.arg).ok_or_else(|| {
            FrtError::Xrt(format!(
                "runtime parameter `{self}` carries argument {}, which is not a scalar",
                self.arg
            ))
        })?;
        Ok(&scalar[..self.bytes as usize])
    }
}

/// A string-or-number JSON value as u64 (xclbinutil quotes; aiecompiler does not).
fn aie_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_str()
        .and_then(|text| text.parse::<u64>().ok())
        .or_else(|| value.as_u64())
}

fn aie_u32(value: &serde_json::Value, field: &str) -> Result<u32> {
    aie_u64(value)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| FrtError::MetadataParse(format!("invalid AIE {field}")))
}

/// The TAPA graph in the xclbin's `AIE_METADATA`, if it has one.
pub fn parse_aie_graph(xclbin: &[u8]) -> Result<Option<AieGraph>> {
    let Some(text) = text_section(xclbin, AIE_METADATA) else {
        return Ok(None);
    };
    let json: serde_json::Value = serde_json::from_slice(text)
        .map_err(|e| FrtError::MetadataParse(format!("AIE_METADATA is not JSON: {e}")))?;
    let meta = &json["aie_metadata"];
    let objects = |key: &str| {
        meta[key]
            .as_object()
            .into_iter()
            .flat_map(serde_json::Map::values)
    };
    let names = [graph_instance(false), graph_instance(true)];
    let Some((name, graph)) = objects("graphs").find_map(|graph| {
        let name = graph["name"].as_str()?;
        names.contains(&name).then_some((name, graph))
    }) else {
        return Ok(None);
    };
    let numbers = |field: &str| {
        graph[field]
            .as_array()
            .into_iter()
            .flatten()
            .map(|value| aie_u32(value, field))
            .collect::<Result<Vec<_>>>()
    };
    let tiles = |columns: &str, rows: &str| {
        let (columns, rows) = (numbers(columns)?, numbers(rows)?);
        if columns.len() != rows.len() {
            return Err(FrtError::MetadataParse(format!(
                "AIE graph `{name}` has {} columns but {} rows",
                columns.len(),
                rows.len()
            )));
        }
        Ok(columns
            .into_iter()
            .zip(rows)
            .map(|(column, row)| AieTile { column, row }))
    };
    let cores = tiles("core_columns", "core_rows")?.collect();
    let iteration_tiles = tiles("iteration_memory_columns", "iteration_memory_rows")?;
    let iteration_addresses = numbers("iteration_memory_addresses")?;
    if iteration_tiles.len() != iteration_addresses.len() {
        return Err(FrtError::MetadataParse(format!(
            "AIE graph `{name}` has {} iteration-memory tiles but {} addresses",
            iteration_tiles.len(),
            iteration_addresses.len()
        )));
    }
    let iterations = iteration_tiles.zip(iteration_addresses).collect();
    let prefix = format!("{name}.rtp_");
    let drain_prefix = format!("{name}.drain_");
    let (mut rtps, mut drains) = (Vec::new(), Vec::new());
    for rtp in objects("RTPs") {
        let Some(alias) = rtp["alias_name"].as_str() else {
            continue;
        };
        let native = || {
            CString::new(alias).map_err(|e| {
                FrtError::MetadataParse(format!("invalid AI Engine parameter {alias:?}: {e}"))
            })
        };
        if alias.starts_with(&drain_prefix) {
            drains.push(native()?);
            continue;
        }
        let Some(rest) = alias.strip_prefix(&prefix) else {
            continue;
        };
        let native_alias = native()?;
        let arg = rest
            .split('_')
            .next()
            .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|id| id.parse().ok());
        let (Some(arg), Some(bytes)) = (arg, aie_u64(&rtp["number_of_bytes"])) else {
            return Err(FrtError::MetadataParse(format!(
                "AI Engine runtime parameter `{alias}` names no kernel argument or size"
            )));
        };
        // TAPA's ADF runtime parameters carry one scalar (see rtp_type).
        if !matches!(bytes, 1 | 2 | 4 | 8) {
            return Err(FrtError::MetadataParse(format!(
                "runtime parameter `{alias}` has an unsupported scalar size of {bytes} bytes"
            )));
        }
        rtps.push(AieRtp {
            alias: native_alias,
            arg,
            bytes: bytes as u32,
            tile: AieTile {
                column: aie_u32(&rtp["ping_buffer_column"], "RTP column")?,
                row: aie_u32(&rtp["ping_buffer_row"], "RTP row")?,
            },
            ping_address: aie_u32(&rtp["ping_buffer_address"], "RTP ping address")?,
            pong_address: aie_u32(&rtp["pong_buffer_address"], "RTP pong address")?,
        });
    }
    Ok(Some(AieGraph {
        run_forever: name == graph_instance(true),
        cores,
        iterations,
        rtps,
        drains,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An xclbin whose table of contents holds one section.
    fn xclbin_with_section(kind: u32, payload: &[u8]) -> Vec<u8> {
        let mut buf = b"xclbin2\0".to_vec();
        buf.resize(496, 0);
        buf[448..452].copy_from_slice(&1u32.to_le_bytes());
        buf[456..460].copy_from_slice(&kind.to_le_bytes());
        buf[480..488].copy_from_slice(&496u64.to_le_bytes());
        buf[488..496].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(payload);
        buf
    }

    /// The graph name selects its run mode. The first index of each
    /// runtime parameter selects the argument even if the kernel and
    /// input have different indices. xclbinutil quotes numeric values.
    #[test]
    fn the_aie_graph_and_its_runtime_parameters_come_from_aie_metadata() {
        let json = br#"{"aie_metadata": {
            "graphs": {"graph0": {"id": "0", "name": "tapa_aie_forever",
                "core_columns": ["24", "25"], "core_rows": ["0", "0"],
                "iteration_memory_columns": ["24", "25"],
                "iteration_memory_rows": ["0", "0"],
                "iteration_memory_addresses": ["8196", "16388"]}},
            "RTPs": {
                "rtp0": {"alias_name": "tapa_aie_forever.rtp_3_0_1",
                         "port_name": "tapa_aie_forever.k_Scale_0.in[1]",
                         "number_of_bytes": "4",
                         "ping_buffer_column": "24", "ping_buffer_row": "0",
                         "ping_buffer_address": 8160, "pong_buffer_address": 8160},
                "rtp1": {"alias_name": "other.rtp_0_x\u0000", "number_of_bytes": "8"}
            }}}"#;
        let mut payload = json.to_vec();
        payload.push(0);
        let graph = parse_aie_graph(&xclbin_with_section(AIE_METADATA, &payload))
            .expect("parse")
            .expect("a graph");
        assert_eq!(graph.name(), "tapa_aie_forever");
        assert_eq!(
            graph,
            AieGraph {
                run_forever: true,
                cores: vec![
                    AieTile { column: 24, row: 0 },
                    AieTile { column: 25, row: 0 }
                ],
                iterations: vec![
                    (AieTile { column: 24, row: 0 }, 0x2004),
                    (AieTile { column: 25, row: 0 }, 0x4004)
                ],
                rtps: vec![AieRtp {
                    alias: c"tapa_aie_forever.rtp_3_0_1".to_owned(),
                    arg: 3,
                    bytes: 4,
                    tile: AieTile { column: 24, row: 0 },
                    ping_address: 0x1fe0,
                    pong_address: 0x1fe0,
                }],
                drains: Vec::new(),
            }
        );
        let mut bad: serde_json::Value = serde_json::from_slice(json).unwrap();
        for (name, size) in [
            ("rtp_3bad_0_1", 4),
            ("rtp_3_0_1\0", 4),
            ("drain_Task_0\0", 4),
            ("rtp_3_0_1", 0),
            ("rtp_3_0_1", 3),
            ("rtp_3_0_1", u64::MAX),
        ] {
            let rtp = &mut bad["aie_metadata"]["RTPs"]["rtp0"];
            rtp["alias_name"] = format!("tapa_aie_forever.{name}").into();
            rtp["number_of_bytes"] = size.into();
            let payload = serde_json::to_vec(&bad).unwrap();
            parse_aie_graph(&xclbin_with_section(AIE_METADATA, &payload))
                .expect_err("invalid runtime parameter");
        }
        let mut rtp = graph.rtps[0].clone();
        let values = Scalars::from([(rtp.arg, frt_cosim::metadata::scalar_word(&[7, 8, 9]))]);
        rtp.bytes = 2;
        assert_eq!(rtp.scalar_value(&values).expect("low bytes"), [7, 8]);
        let pl_only = xclbin_with_section(2, b"<?xml?>");
        assert_eq!(parse_aie_graph(&pl_only).expect("parse"), None);
    }

    #[test]
    fn embedded_metadata_stops_at_its_section_boundary() {
        const METADATA: &str = r#"<?xml version="1.0"?><project><kernel name="vadd"/></project>"#;
        let mut xclbin = xclbin_with_section(2, METADATA.as_bytes());
        xclbin.extend_from_slice(br#"{"trailing": "<kernel is not metadata>"}"#);
        assert_eq!(extract_embedded_xml(&xclbin).expect("extract"), METADATA);
    }

    #[test]
    fn a_container_without_metadata_is_an_error() {
        let xclbin = xclbin_with_section(25, br#"<?xml version="1.0"?><ip_catalog/>"#);
        let err = extract_embedded_xml(&xclbin).expect_err("no kernel section");
        assert!(err.to_string().contains("EMBEDDED_METADATA"), "{err}");
    }

    #[test]
    fn a_file_that_is_not_an_xclbin_is_an_error() {
        let err = extract_embedded_xml(b"not an xclbin at all").expect_err("bad magic");
        assert!(err.to_string().contains("xclbin2"), "{err}");
    }

    #[test]
    fn extract_platform_vbnv_from_header() {
        // Build a minimal xclbin-like buffer with the VBNV at offset 352.
        let mut buf = vec![0u8; 416];
        let vbnv = b"xilinx_u250_gen3x16_xdma_4_1_202210_1";
        buf[352..352 + vbnv.len()].copy_from_slice(vbnv);
        assert_eq!(
            extract_platform_vbnv(&buf),
            Some("xilinx_u250_gen3x16_xdma_4_1_202210_1")
        );
    }

    #[test]
    fn extract_platform_vbnv_empty_returns_none() {
        let buf = vec![0u8; 416];
        assert_eq!(extract_platform_vbnv(&buf), None);
    }

    #[test]
    fn extract_platform_vbnv_short_buffer_returns_none() {
        let buf = vec![0u8; 100]; // Too short
        assert_eq!(extract_platform_vbnv(&buf), None);
    }
}
