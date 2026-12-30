//! The one reader for Vitis kernel metadata XML.
//!
//! The same document describes a kernel whether it arrives as `kernel.xml`
//! inside an `.xo`/`.zip` or as the `EMBEDDED_METADATA` section of an
//! `.xclbin`. Both runtimes read it through this module; the fields each
//! one ignores are simply the fields it does not need.

use super::{ArgKind, ArgSpec, Register, StreamDir};
use crate::error::{CosimError, Result};
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
use tapa_protocol::{kernel_port_index, AXI_ADDR_WIDTH, COSIM_STREAM_DEPTH};

/// What the `<core target="...">` attribute says the binary was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XclbinTarget {
    /// Real hardware.
    Flat,
    HwEmu,
    SwEmu,
}

/// Everything this XML states about a kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelXml {
    pub top_name: String,
    /// `<platform name="...">`, empty when the document omits it (as
    /// `kernel.xml` inside an `.xo` does).
    pub platform: String,
    pub target: XclbinTarget,
    /// The xclbin carries TAPA's PL graph-control kernel.
    pub aie_pl_control: bool,
    /// Unique kernel argument IDs in ascending order. Gaps are permitted.
    pub args: Vec<ArgSpec>,
}

/// Port attributes an `<arg>` defers to: mmap and stream widths live on
/// `<port>`, and a stream's direction is only stated there.
#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct PortInfo<'a> {
    #[serde(rename = "@name", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "@mode", borrow)]
    mode: Cow<'a, str>,
    #[serde(rename = "@dataWidth", deserialize_with = "optional_width")]
    data_width: Option<u32>,
}

/// Raw attributes retain Vitis's distinct bit-width and byte-size units.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawArg<'a> {
    #[serde(rename = "@name")]
    name: String,
    #[serde(rename = "@id", deserialize_with = "arg_id")]
    id: u32,
    #[serde(rename = "@addressQualifier", deserialize_with = "arg_qualifier")]
    qualifier: u32,
    #[serde(rename = "@port")]
    port: String,
    #[serde(
        rename = "@dataWidth",
        alias = "@width",
        deserialize_with = "optional_width"
    )]
    data_width: Option<u32>,
    #[serde(rename = "@addrWidth", deserialize_with = "optional_width")]
    addr_width: Option<u32>,
    #[serde(rename = "@depth", deserialize_with = "stream_depth")]
    depth: Option<u32>,
    #[serde(rename = "@hostSize", deserialize_with = "optional_size")]
    host_size_bytes: Option<u32>,
    #[serde(rename = "@size", deserialize_with = "optional_size")]
    size_bytes: Option<u32>,
    #[serde(rename = "@offset", deserialize_with = "optional_size")]
    offset: Option<u32>,
    #[serde(rename = "@type", borrow)]
    c_type: Cow<'a, str>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawKernel<'a> {
    #[serde(rename = "@name")]
    name: String,
    #[serde(rename = "$value", borrow)]
    entries: Vec<KernelElement<'a>>,
}

/// XO metadata groups declarations; Vitis flattens them in xclbin metadata.
/// A single sequence accepts both layouts, even in the same kernel.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum KernelElement<'a> {
    Port(#[serde(borrow)] PortInfo<'a>),
    Ports {
        #[serde(rename = "port", default, borrow)]
        entries: Vec<PortInfo<'a>>,
    },
    Arg(#[serde(borrow)] RawArg<'a>),
    Args {
        #[serde(rename = "arg", default, borrow)]
        entries: Vec<RawArg<'a>>,
    },
    #[serde(other)]
    Other,
}

/// Parse plain attributes in place. Decoded XML escapes may need their own text.
#[derive(Deserialize)]
struct XmlText<'a>(#[serde(borrow)] Cow<'a, str>);

fn optional_width<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<u32>, D::Error> {
    let XmlText(value) = XmlText::deserialize(de)?;
    value.parse().map(Some).map_err(|error| {
        serde::de::Error::custom(format!(
            "malformed width {value:?} in kernel metadata XML: {error}"
        ))
    })
}

fn optional_size<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<u32>, D::Error> {
    let XmlText(value) = XmlText::deserialize(de)?;
    let s = value.trim();
    let size = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => s.parse(),
    };
    size.map(Some).map_err(|_parse_err| {
        serde::de::Error::custom(format!(
            "malformed byte size {value:?} in kernel metadata XML"
        ))
    })
}

/// Reuse the first group as the destination for any later declarations.
fn append_group<T>(declarations: &mut Vec<T>, entries: Vec<T>) {
    if declarations.is_empty() {
        *declarations = entries;
    } else {
        declarations.extend(entries);
    }
}

pub fn parse(xml: &str) -> Result<KernelXml> {
    // Reader offsets exclude the UTF-8 BOM. Slice kernels from the same origin.
    let xml = xml.trim_start_matches('\u{feff}');
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    let decode =
        |body| quick_xml::de::from_str::<RawKernel<'_>>(body).map_err(CosimError::metadata);
    let mut kernel = None;
    let mut lone_controller = None;
    let mut platform = String::new();
    let mut target = XclbinTarget::Flat;
    let mut aie_pl_control = false;

    loop {
        let start = reader.buffer_position() as usize;
        let element = match reader.read_event() {
            Ok(Event::Start(e)) if matches!(e.name().0, "core" | "kernel") => e,
            Ok(Event::Start(e)) if e.name().0 == "platform" && platform.is_empty() => e,
            Ok(Event::Eof) => break,
            Ok(_) => continue,
            Err(e) => return Err(CosimError::metadata(e)),
        };
        let name = element.name();
        let mut vlnv = Cow::Borrowed("");
        let mut controller = false;
        for attr in element.attributes() {
            let attr = attr.map_err(CosimError::metadata)?;
            let value = || {
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map_err(CosimError::metadata)
            };
            match (name.0, attr.key.0) {
                ("platform", "name" | "vbnv" | "platformVBNV") => {
                    value()?.trim().clone_into(&mut platform);
                    if !platform.is_empty() {
                        break;
                    }
                }
                ("core", "target") => target = parse_target(&value()?),
                ("kernel", "name") => controller = value()? == "tapa_aie_pl_control",
                ("kernel", "vlnv") => vlnv = value()?,
                _ => {}
            }
        }
        if name.0 != "kernel" {
            continue;
        }
        // Also check the XML structure of auxiliary and duplicate kernels.
        reader.read_to_end(name).map_err(CosimError::metadata)?;
        let body = &xml[start..reader.buffer_position() as usize];
        if controller {
            // A standalone user top may share the PL controller's name.
            lone_controller =
                (!aie_pl_control && vlnv == "tapa:xrtl:tapa_aie_pl_control:1.0").then_some(body);
            aie_pl_control = true;
            continue;
        }
        if vlnv == "xilinx.com:ip:ai_engine:1.0" {
            continue;
        }
        if kernel.is_some() {
            return Err(CosimError::Metadata(
                "multiple <kernel> elements in kernel metadata XML; cosim packages must contain exactly one kernel".into(),
            ));
        }
        kernel = Some(decode(body)?);
    }

    if let (None, Some(body)) = (&kernel, lone_controller) {
        kernel = Some(decode(body)?);
        aie_pl_control = false;
    }
    let kernel = kernel
        .filter(|kernel| !kernel.name.is_empty())
        .ok_or_else(|| {
            CosimError::Metadata("no kernel name found in kernel metadata XML".into())
        })?;
    let (mut ports, mut raw_args) = (Vec::new(), Vec::new());
    for entry in kernel.entries {
        match entry {
            KernelElement::Port(port) => ports.push(port),
            KernelElement::Ports { entries } => append_group(&mut ports, entries),
            KernelElement::Arg(arg) => raw_args.push(arg),
            KernelElement::Args { entries } => append_group(&mut raw_args, entries),
            KernelElement::Other => {}
        }
    }
    let ports = kernel_port_index(
        ports
            .iter()
            .filter_map(|port| (!port.name.is_empty()).then_some((port.name.as_ref(), port))),
    )
    .map_err(CosimError::metadata)?;
    // Resolve only after reading all ports: XML child order does not change the ABI.
    let mut args = raw_args
        .into_iter()
        .map(|arg| resolve_arg(ports.get(arg.port.as_str()).copied(), arg))
        .collect::<Result<Vec<_>>>()?;
    args.shrink_to_fit();
    args.sort_unstable_by_key(|arg| arg.id);
    super::check_arg_ids(&args)?;
    Ok(KernelXml {
        top_name: kernel.name,
        platform,
        target,
        aie_pl_control,
        args,
    })
}

/// Vitis writes 32-bit ports when it writes no width at all.
const DEFAULT_DATA_WIDTH: u32 = 32;

fn parse_target(raw: &str) -> XclbinTarget {
    let target = raw.to_ascii_lowercase();
    if target.contains("hw_em") {
        XclbinTarget::HwEmu
    } else if target.contains("csim") || target.contains("sw_em") {
        XclbinTarget::SwEmu
    } else {
        XclbinTarget::Flat
    }
}

fn parse_attr(value: &str, attr: &str) -> Result<u32> {
    value.parse().map_err(|_parse_err| {
        CosimError::Metadata(format!("malformed {attr} {value:?} in kernel metadata XML"))
    })
}

fn arg_id<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<u32, D::Error> {
    parse_attr(&XmlText::deserialize(de)?.0, "id").map_err(serde::de::Error::custom)
}

fn arg_qualifier<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<u32, D::Error> {
    parse_attr(&XmlText::deserialize(de)?.0, "addressQualifier").map_err(serde::de::Error::custom)
}

fn stream_depth<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<u32>, D::Error> {
    let XmlText(value) = XmlText::deserialize(de)?;
    value
        .parse::<std::num::NonZeroU32>()
        .map(|depth| Some(depth.get()))
        .map_err(|_parse_err| {
            serde::de::Error::custom(format!(
                "invalid stream depth {value:?} in kernel metadata XML (want an integer >= 1)"
            ))
        })
}

fn resolve_arg(port: Option<&PortInfo<'_>>, arg: RawArg<'_>) -> Result<ArgSpec> {
    // The bus declaration takes precedence. A pointer's size does not
    // describe the width of the data it addresses.
    let width = port
        .and_then(|p| p.data_width)
        .or(arg.data_width)
        .unwrap_or(DEFAULT_DATA_WIDTH);
    let kind = match arg.qualifier {
        0 => ArgKind::Scalar {
            width: scalar_width(&arg)?,
        },
        1 => ArgKind::Mmap {
            data_width: width,
            addr_width: arg.addr_width.unwrap_or(AXI_ADDR_WIDTH),
            ring: arg.c_type.starts_with(tapa_ir::graph::RING_TYPE_PREFIX)
                && arg.c_type.ends_with('>'),
        },
        4 => ArgKind::Stream {
            width,
            depth: arg.depth.unwrap_or(COSIM_STREAM_DEPTH),
            dir: stream_dir(port, &arg.port),
        },
        q => {
            return Err(CosimError::Metadata(format!(
                "unknown addressQualifier {q} for arg {}",
                arg.name
            )))
        }
    };
    let arg = ArgSpec {
        name: arg.name,
        id: arg.id,
        kind,
        port: (!arg.port.is_empty()).then_some(arg.port),
        register: arg.offset.map_or(Register::Missing, Register::Declared),
    };
    if let Register::Declared(offset) = arg.register {
        arg.register_span(offset)?;
    }
    Ok(arg)
}

/// `hostSize` counts host bytes. The register footprint `size` can be
/// larger (two host bytes and a four-byte register for `uint16_t`) or
/// smaller (16 host bytes but only three words for `ap_uint<80>`). A
/// fourth word in the latter case would overwrite the control register.
fn scalar_width(arg: &RawArg<'_>) -> Result<u32> {
    if let Some(width) = arg.data_width {
        return Ok(width);
    }
    let bytes = if let Some(host) = arg.host_size_bytes {
        host.min(arg.size_bytes.unwrap_or(host))
    } else if let Some(width) = c_scalar_type_bits(&arg.c_type) {
        return Ok(width);
    } else {
        arg.size_bytes.ok_or_else(|| {
            CosimError::Metadata(format!(
                "cannot determine scalar width for arg {:?}: no dataWidth/width, hostSize, \
                 recognizable type (got {:?}), or size attribute",
                arg.name, arg.c_type
            ))
        })?
    };
    let width = u64::from(bytes) * 8;
    u32::try_from(width).map_err(|err| {
        CosimError::Metadata(format!(
            "scalar width {width} of argument {:?} overflows 32 bits: {err}",
            arg.name
        ))
    })
}

/// TAPA names stream ports after the bare argument (`a`), so the
/// `s_axis`/`istream` spelling only decides for foreign `.xo` files that
/// carry no `<port mode="...">`.
fn stream_dir(port: Option<&PortInfo<'_>>, port_name: &str) -> StreamDir {
    match port.map(|p| p.mode.as_ref()) {
        Some("read_only") => StreamDir::In,
        Some("write_only") => StreamDir::Out,
        _ if port_name.starts_with("s_axis") || port_name.contains("istream") => StreamDir::In,
        _ => StreamDir::Out,
    }
}

/// Bit width of a primitive C scalar type name from Vitis arg metadata
/// (`type="uint16_t"`); returns `None` for pointers, composites, and other
/// non-primitive spellings so callers can fall back to `size`.
fn c_scalar_type_bits(ty: &str) -> Option<u32> {
    // C integer specifiers are unordered. Remove each modifier once so
    // conflicting signs and repeated words cannot look like valid types.
    let (mut qualified, mut sign, mut int) = (false, false, false);
    let mut base = None;
    for word in ty.split_whitespace() {
        match word {
            "const" if !qualified => qualified = true,
            "signed" | "unsigned" if !sign => sign = true,
            "int" if !int => int = true,
            "long" if base == Some("long") => base = Some("long long"),
            _ if base.is_none() => base = Some(word),
            _ => return None,
        }
    }
    match base {
        None if sign || int => Some(32),
        Some("char") if !int => Some(8),
        Some("short") => Some(16),
        Some("long" | "long long") => Some(64),
        _ if sign || int => None,
        Some("bool" | "int8_t" | "uint8_t") => Some(8),
        Some("int16_t" | "uint16_t") => Some(16),
        Some("int32_t" | "uint32_t" | "float") => Some(32),
        Some("int64_t" | "uint64_t" | "double") => Some(64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_arg(name: &str, qualifier: u32, attrs: &str) -> Result<KernelXml> {
        parse(&format!(
            r#"<?xml version="1.0"?>
<root><kernel name="k"><args>
  <arg name="{name}" addressQualifier="{qualifier}" {attrs}/>
</args></kernel></root>"#
        ))
    }

    fn arg<'a>(parsed: &'a KernelXml, name: &str) -> &'a ArgSpec {
        parsed
            .args
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no arg {name:?} in {:?}", parsed.args))
    }

    #[test]
    fn multiple_kernels_are_rejected_instead_of_merged() {
        let err = parse(
            r#"<?xml version="1.0"?>
<project>
  <kernel name="a"><args>
    <arg name="x" addressQualifier="0" id="0" dataWidth="32"/>
  </args></kernel>
  <kernel name="b"><args>
    <arg name="y" addressQualifier="0" id="0" dataWidth="32"/>
  </args></kernel>
</project>"#,
        )
        .expect_err("two <kernel> elements must not merge into one arg list");
        assert!(err.to_string().contains("multiple <kernel>"), "{err}");
    }

    #[test]
    fn aie_pl_control_is_auxiliary_not_a_second_user_kernel() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
<project>
  <kernel name="vadd"><args>
    <arg name="n" addressQualifier="0" id="0" dataWidth="32"/>
  </args></kernel>
  <kernel name="tapa_aie_pl_control" language="c" type="rtl"><args>
    <arg name="output" addressQualifier="4" id="0"/>
    <arg name="id" addressQualifier="0" id="1" dataWidth="32"/>
    <arg name="program" addressQualifier="1" id="2" type="uint32_t*"/>
  </args></kernel>
</project>"#,
        )
        .expect("parse PL-controlled xclbin");
        assert_eq!(parsed.top_name, "vadd");
        assert!(parsed.aie_pl_control);
        assert_eq!(parsed.args.len(), 1);
        assert_eq!(parsed.args[0].name, "n");
    }

    #[test]
    fn a_lone_rtl_top_can_use_the_pl_controller_name() {
        let rtl = r#"<kernel name="tapa_aie_pl_control" vlnv="tapa:xrtl:tapa_aie_pl_control:1.0">
          <args><arg name="seed" hostSize="0x4"/></args>
        </kernel>"#;
        let top = parse(rtl).expect("TAPA RTL top");
        assert_eq!(top.top_name, "tapa_aie_pl_control");
        assert_eq!(top.args[0].name, "seed");
        assert!(!top.aie_pl_control);
        assert_eq!(parse(&rtl.replace('_', "&#x5f;")).unwrap(), top);
        parse(&rtl.replace("tapa:xrtl:", "xilinx.com:hls:"))
            .expect_err("an HLS controller alone has no user kernel");

        let xml = format!(r#"<project>{rtl}<kernel name="user"/></project>"#);
        let pair = parse(&xml).expect("a separate user kernel keeps priority");
        assert_eq!(pair.top_name, "user");
        assert!(pair.aie_pl_control);
    }

    #[test]
    fn xclbin_metadata_yields_kernel_platform_and_target() {
        let xml = r#"<?xml version="1.0"?>
<project>
  <platform name="xilinx_u250_gen3x16_xdma_3_1_202020_1">
    <device><core target="hw_em">
      <kernel name="vadd">
        <port name="m_axi_a" mode="master" dataWidth="512"/>
        <arg name="a" addressQualifier="1" id="0" port="m_axi_a" size="0x8"/>
        <arg name="n" addressQualifier="0" id="1" type="uint32_t" hostSize="0x4"/>
      </kernel>
      <kernel name="ai_engine_0" vlnv="xilinx.com:ip:ai_engine:1.0">
        <arg name="a_q" addressQualifier="4" id="0" port="S00_AXIS" type="void*"/>
      </kernel>
    </core></device>
  </platform>
</project>"#;
        let parsed = parse(xml).expect("parse");
        assert_eq!(parse(&xml.replace('_', "&#95;")).unwrap(), parsed);
        assert_eq!(parse(&format!("\u{feff}{xml}")).unwrap(), parsed);
        assert_eq!(parsed.top_name, "vadd");
        assert_eq!(parsed.platform, "xilinx_u250_gen3x16_xdma_3_1_202020_1");
        assert_eq!(parsed.target, XclbinTarget::HwEmu);
        assert_eq!(
            arg(&parsed, "a").kind,
            ArgKind::Mmap {
                data_width: 512,
                addr_width: 64,
                ring: false,
            }
        );
        assert_eq!(arg(&parsed, "n").kind, ArgKind::Scalar { width: 32 });
    }

    #[test]
    fn grouped_and_flat_declarations_share_argument_ids_and_physical_ports() {
        let xml = r#"<root><kernel name="f">
            <ports><port name="q" mode="read_only"/></ports>
            <args><arg name="buf" id="7" addressQualifier="1"/></args>
            <port name="q" mode="read_only"/>
            <arg name="q" id="2" addressQualifier="4" port="q"/>
            </kernel></root>"#;
        let parsed = parse(xml).expect("sparse argument ids");
        assert_eq!(
            parsed
                .args
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            ["q", "buf"]
        );
        let error = parse(&xml.replace('7', "2")).expect_err("one host slot cannot bind two ports");
        assert!(error.to_string().contains("share id 2"), "{error}");
        let conflict = xml.replacen("read_only", "write_only", 1);
        let error = parse(&conflict).expect_err("two directions for q");
        assert!(error.to_string().contains("port `q`"), "{error}");
    }

    #[test]
    fn a_kernel_xml_without_a_platform_still_parses() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
<root><kernel name="vadd"><args>
  <arg name="n" addressQualifier="0" id="0" dataWidth="32"/>
</args></kernel></root>"#,
        )
        .expect("parse");
        assert_eq!(parsed.top_name, "vadd");
        assert!(parsed.platform.is_empty());
        assert_eq!(parsed.target, XclbinTarget::Flat);
    }

    #[test]
    fn sw_emu_targets_are_recognized_under_both_spellings() {
        assert_eq!(parse_target("sw_emu"), XclbinTarget::SwEmu);
        assert_eq!(parse_target("csim"), XclbinTarget::SwEmu);
        assert_eq!(parse_target("hw_emu"), XclbinTarget::HwEmu);
        assert_eq!(parse_target("hw"), XclbinTarget::Flat);
    }

    #[test]
    fn mmap_and_stream_widths_come_from_the_port_table() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
<root><kernel name="top">
  <args>
    <arg name="a" addressQualifier="1" id="0" port="m_axi_a" dataWidth="32"/>
    <arg name="s" addressQualifier="4" id="1" port="s&amp;t" dataWidth="16" depth="8"/>
    <arg name="t" addressQualifier="4" id="2" port="t"/>
    <arg name="b" addressQualifier="1" id="3" port="m_axi_b" dataWidth="512"/>
    <arg name="c" addressQualifier="1" id="4" port="m_axi_c"/>
    <arg name="u" addressQualifier="4" id="5" port="u" dataWidth="128" depth="2"/>
    <arg name="v" addressQualifier="4" id="6" port="v"/>
  </args>
  <ports>
    <port name="m_axi_a" mode="master" dataWidth="512"/>
    <port name="s&amp;t" mode="read_only" dataWidth="128"/>
    <port name="t" mode="write_only" dataWidth="64"/>
    <port name="m_axi_b" mode="master"/>
    <port name="m_axi_c" mode="master"/>
    <port name="u" mode="read_only"/>
    <port name="v" mode="write_only"/>
  </ports>
</kernel></root>"#,
        )
        .expect("parse");
        for (name, width) in [("a", 512), ("b", 512), ("c", DEFAULT_DATA_WIDTH)] {
            assert_eq!(
                arg(&parsed, name).kind,
                ArgKind::Mmap {
                    data_width: width,
                    addr_width: AXI_ADDR_WIDTH,
                    ring: false,
                },
                "mmap {name}"
            );
        }
        for (name, width, depth, dir) in [
            ("s", 128, 8, StreamDir::In),
            ("t", 64, COSIM_STREAM_DEPTH, StreamDir::Out),
            ("u", 128, 2, StreamDir::In),
            ("v", DEFAULT_DATA_WIDTH, COSIM_STREAM_DEPTH, StreamDir::Out),
        ] {
            assert_eq!(
                arg(&parsed, name).kind,
                ArgKind::Stream { width, depth, dir },
                "stream {name}"
            );
        }
    }

    #[test]
    fn stream_direction_falls_back_to_the_port_name_without_a_port_table() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
<root><kernel name="top"><args>
  <arg name="a" addressQualifier="4" id="0" port="s_axis_a"/>
  <arg name="b" addressQualifier="4" id="1" port="m_axis_b"/>
</args></kernel></root>"#,
        )
        .expect("parse");
        assert!(matches!(
            arg(&parsed, "a").kind,
            ArgKind::Stream {
                dir: StreamDir::In,
                ..
            }
        ));
        assert!(matches!(
            arg(&parsed, "b").kind,
            ArgKind::Stream {
                dir: StreamDir::Out,
                ..
            }
        ));
    }

    #[test]
    fn scalar_width_uses_primitive_specifiers_before_the_register_size() {
        for (attrs, width) in [
            (r#"size="0x8""#, 64),
            (r#"size="0x8" type="constint""#, 64),
            (r#"size="0x8" type="const int""#, 32),
            (r#"size="0x8" type="signed""#, 32),
            (r#"size="0x4" type="const signed  short int""#, 16),
            (r#"size="0x8" type="signed unsigned int""#, 64),
            (r#"type="long unsigned long int""#, 64),
        ] {
            let parsed = parse_arg("n", 0, &format!(r#"id="0" {attrs}"#)).expect("parse");
            assert_eq!(arg(&parsed, "n").kind, ArgKind::Scalar { width }, "{attrs}");
        }
    }

    #[test]
    fn typedef_id_width_comes_from_host_size() {
        // A `Pid` typedef: register-padded `size`, true width in `hostSize`.
        let parsed =
            parse_arg("pid", 0, r#"id="0" type="Pid" hostSize="0x2" size="0x4""#).expect("parse");
        assert_eq!(arg(&parsed, "pid").kind, ArgKind::Scalar { width: 16 });
    }

    /// TAPA's kernel.xml for `Scalars(..., tapa::u<80> a, ..., tapa::u<12> c)`
    /// as Vitis HLS 2025.2 lays the registers out: `a`'s value spans its
    /// three data words (12 bytes), not its 16-byte host object, whose fourth
    /// word is `a`'s control register; `c` spans its two host bytes.
    #[test]
    fn a_scalar_spans_the_smaller_of_its_host_object_and_registers() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
<root><kernel name="Scalars"><args>
  <arg name="a" addressQualifier="0" id="1" port="s_axi_control" size="0xc" offset="0x1c" hostSize="0x10" type="tapa::u&lt;80&gt;"/>
  <arg name="c" addressQualifier="0" id="3" port="s_axi_control" size="0x4" offset="0x34" hostSize="0x2" type="tapa::u&lt;12&gt;"/>
</args></kernel></root>"#,
        )
        .expect("parse");
        assert_eq!(arg(&parsed, "a").kind, ArgKind::Scalar { width: 96 });
        assert_eq!(arg(&parsed, "c").kind, ArgKind::Scalar { width: 16 });
    }

    #[test]
    fn explicit_bit_width_wins_over_size() {
        let parsed = parse_arg("n", 0, r#"id="0" dataWidth="16" size="0x4""#).expect("parse");
        assert_eq!(arg(&parsed, "n").kind, ArgKind::Scalar { width: 16 });
    }

    #[test]
    fn a_scalar_with_no_width_source_is_an_error_naming_the_arg() {
        let err =
            parse_arg("mystery", 0, r#"id="0" type="WeirdStruct""#).expect_err("no width source");
        let msg = err.to_string();
        assert!(msg.contains("mystery"), "{msg}");
        assert!(msg.contains("WeirdStruct"), "{msg}");
    }

    #[test]
    fn scalar_bit_counts_and_register_addresses_must_fit() {
        for attrs in [
            r#"addressQualifier="0" size="0x20000000""#,
            r#"addressQualifier="0" hostSize="0x20000000""#,
            r#"addressQualifier="0" dataWidth="33" offset="0xfffffffc""#,
            r#"addressQualifier="1" offset="0xfffffffc""#,
        ] {
            let xml = format!(r#"<kernel name="k"><arg name="n" {attrs}/></kernel>"#);
            let err = parse(&xml).expect_err("unrepresentable scalar or register");
            assert!(err.to_string().contains("overflows"), "{err}");
        }
    }

    #[test]
    fn malformed_numeric_attributes_are_errors() {
        for entry in [
            r#"<arg name="a" addressQualifier="1" id="0" port="m_axi_a" dataWidth="wide"/>"#,
            r#"<arg name="a" addressQualifier="1" id="0" port="m_axi_a" addrWidth="wide"/>"#,
            r#"<arg name="n" addressQualifier="0" id="0" hostSize="wide" size="0x4"/>"#,
            r#"<arg name="n" addressQualifier="0" id="0" type="uint16_t" size="wide"/>"#,
        ] {
            let xml = format!(
                r#"<?xml version="1.0"?><root><kernel name="k"><args>{entry}</args></kernel></root>"#
            );
            let err = parse(&xml).expect_err("malformed numeric attribute");
            assert!(err.to_string().contains("wide"), "{err}");
        }
    }

    #[test]
    fn a_malformed_arg_id_is_an_error_not_arg_zero() {
        let err = parse_arg("n", 0, r#"id="0x1" dataWidth="32""#).expect_err("malformed id");
        assert!(err.to_string().contains("malformed id"), "{err}");
    }

    #[test]
    fn a_zero_stream_depth_is_an_error() {
        let err = parse_arg("s", 4, r#"id="0" port="s" depth="0""#).expect_err("zero depth");
        assert!(err.to_string().contains("invalid stream depth"), "{err}");
    }

    #[test]
    fn a_missing_kernel_name_is_an_error() {
        let err = parse(r#"<?xml version="1.0"?><root><args/></root>"#).expect_err("no kernel");
        assert!(err.to_string().contains("no kernel name"), "{err}");
    }
}
