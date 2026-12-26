//! The one reader for Vitis kernel metadata XML.
//!
//! The same document describes a kernel whether it arrives as `kernel.xml`
//! inside an `.xo`/`.zip` or as the `EMBEDDED_METADATA` section of an
//! `.xclbin`. Both runtimes read it through this module; the fields each
//! one ignores are simply the fields it does not need.

use super::{ArgKind, ArgSpec, StreamDir, StreamProtocol};
use crate::error::{CosimError, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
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
struct RawArg {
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
    #[serde(rename = "@type")]
    c_type: String,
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
    Arg(RawArg),
    Args {
        #[serde(rename = "arg", default)]
        entries: Vec<RawArg>,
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
        let mut ai_engine = false;
        let mut controller = false;
        for attr in element.attributes().flatten() {
            match (name.0, attr.key.0, attr.value.as_ref()) {
                ("platform", "name" | "vbnv" | "platformVBNV", value) => {
                    value.trim().clone_into(&mut platform);
                    if !platform.is_empty() {
                        break;
                    }
                }
                ("core", "target", value) => target = parse_target(value),
                ("kernel", "name", "tapa_aie_pl_control") => {
                    controller = true;
                    break;
                }
                ("kernel", "vlnv", "xilinx.com:ip:ai_engine:1.0") => ai_engine = true,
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
            lone_controller = (!aie_pl_control).then_some((element, body));
            aie_pl_control = true;
            continue;
        }
        if ai_engine {
            continue;
        }
        if kernel.is_some() {
            return Err(CosimError::Metadata(
                "multiple <kernel> elements in kernel metadata XML; cosim packages must contain exactly one kernel".into(),
            ));
        }
        kernel = Some(decode(body)?);
    }

    // A standalone RTL top may have the controller's name. Its VLNV
    // identifies the user kernel only when no other candidate exists.
    if let (None, Some((tag, body))) = (&kernel, lone_controller) {
        const RTL_VLNV: &str = "tapa:xrtl:tapa_aie_pl_control:1.0";
        if matches!(tag.try_get_attribute("vlnv"), Ok(Some(v)) if v.value == RTL_VLNV) {
            aie_pl_control = false;
            kernel = Some(decode(body)?);
        }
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
    args.sort_unstable_by_key(|arg| arg.id);
    if let Some([a, b]) = args.array_windows().find(|[a, b]| a.id == b.id) {
        return Err(CosimError::Metadata(format!(
            "kernel arguments {:?} and {:?} share id {}",
            a.name, b.name, a.id
        )));
    }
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

fn resolve_arg(port: Option<&PortInfo<'_>>, arg: RawArg) -> Result<ArgSpec> {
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
        },
        4 => ArgKind::Stream {
            width,
            depth: arg.depth.unwrap_or(COSIM_STREAM_DEPTH),
            dir: stream_dir(port, &arg.port),
            protocol: StreamProtocol::Axis,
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
        host_type: arg.c_type,
        offset: arg.offset,
    };
    if let Some(offset) = arg.offset {
        arg.register_span(offset)?;
    }
    Ok(arg)
}

/// Scalar register width must match the kernel's declaration or XRT
/// rejects the argument, so there is no silent default. `hostSize` is the
/// host object's bytes; `size` is the `s_axi` register footprint, ceil(W/32)
/// words, so 4-byte-padded for sub-32-bit scalars (a `uint16_t` arg ships
/// `hostSize="0x2"` with `size="0x4"`) and narrower than the object for an
/// arbitrary-precision one (an `ap_uint<80>` ships `hostSize="0x10"` with
/// `size="0xc"`, and a fourth word would land on its control register).
/// The value spans the smaller of the two. `type` can be a bare typedef name.
fn scalar_width(arg: &RawArg) -> Result<u32> {
    let host_bytes = match (arg.host_size_bytes, arg.size_bytes) {
        (Some(host), Some(size)) => Some(host.min(size)),
        (host, _) => host,
    };
    let bits = |bytes: u32| u64::from(bytes) * 8;
    let width = arg
        .data_width
        .map(u64::from)
        .or_else(|| host_bytes.map(bits))
        .or_else(|| c_scalar_type_bits(&arg.c_type).map(u64::from))
        .or_else(|| arg.size_bytes.map(bits))
        .ok_or_else(|| {
            CosimError::Metadata(format!(
                "cannot determine scalar width for arg {:?}: no dataWidth/width, hostSize, \
                 recognizable type (got {:?}), or size attribute",
                arg.name, arg.c_type
            ))
        })?;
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
    let ty = ty.trim();
    let base = match ty.split_once(char::is_whitespace) {
        Some(("const", rest)) => rest.trim_start(),
        _ => ty,
    };
    match base {
        "bool" | "char" | "signed char" | "unsigned char" | "int8_t" | "uint8_t" => Some(8),
        "short" | "short int" | "unsigned short" | "unsigned short int" | "int16_t"
        | "uint16_t" => Some(16),
        "int" | "unsigned" | "unsigned int" | "int32_t" | "uint32_t" | "float" => Some(32),
        "long" | "long int" | "unsigned long" | "unsigned long int" | "long long"
        | "unsigned long long" | "int64_t" | "uint64_t" | "double" => Some(64),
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
        parse(&rtl.replace("tapa:xrtl:", "xilinx.com:hls:"))
            .expect_err("an HLS controller alone has no user kernel");

        let xml = format!(r#"<project>{rtl}<kernel name="user"/></project>"#);
        let pair = parse(&xml).expect("a separate user kernel keeps priority");
        assert_eq!(pair.top_name, "user");
        assert!(pair.aie_pl_control);
    }

    #[test]
    fn xclbin_metadata_yields_kernel_platform_and_target() {
        let parsed = parse(
            r#"<?xml version="1.0"?>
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
</project>"#,
        )
        .expect("parse");
        assert_eq!(parsed.top_name, "vadd");
        assert_eq!(parsed.platform, "xilinx_u250_gen3x16_xdma_3_1_202020_1");
        assert_eq!(parsed.target, XclbinTarget::HwEmu);
        assert_eq!(
            arg(&parsed, "a").kind,
            ArgKind::Mmap {
                data_width: 512,
                addr_width: 64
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
                    addr_width: AXI_ADDR_WIDTH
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
                ArgKind::Stream {
                    width,
                    depth,
                    dir,
                    protocol: StreamProtocol::Axis
                },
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
    fn scalar_width_falls_back_to_vitis_size_bytes() {
        // A typedef such as `using constint = uint64_t` can start with "const".
        for (ty, width) in [
            ("", 64),
            (r#"type="constint""#, 64),
            (r#"type="const int""#, 32),
        ] {
            let attrs = format!(r#"id="0" size="0x8" offset="0x10" {ty}"#);
            let parsed = parse_arg("n", 0, &attrs).expect("parse");
            assert_eq!(arg(&parsed, "n").kind, ArgKind::Scalar { width }, "{ty}");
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
