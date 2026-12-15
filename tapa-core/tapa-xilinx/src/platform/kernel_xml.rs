//! `kernel.xml` emission for `.xo` packaging.
//!
//! The element tree and attribute ordering matter for Vivado's
//! `package_xo`, so the emitted text follows the `kernel.xml.j2`
//! template byte-for-byte (modulo XML-escaping invariants).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

use tapa_protocol::{axis_data_width, M_AXI_PREFIX, S_AXI_NAME};

use crate::error::{Result, XilinxError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortCategory {
    Scalar,
    /// Memory-mapped AXI master (MMAP).
    MAxi,
    /// AXI-Stream input (ISTREAM).
    IStream,
    /// AXI-Stream output (OSTREAM).
    OStream,
    /// A control register at the offset HLS gave it, past every argument
    /// the host program binds: a ring's (see `tapa_ir::ring_registers`).
    Register {
        offset: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelXmlPort {
    pub name: String,
    pub category: PortCategory,
    /// Bit width; 32 for a typical `int` scalar, 512 for a wide MMAP
    /// channel, etc. Stream payload widths are rounded to whole bytes when
    /// emitting the AXIS dataWidth attribute.
    pub width: u32,
    /// Optional interface name override, excluding the `m_axi_` prefix.
    /// Streams and memory default to `name`, scalars to the control interface.
    /// Explicit registers always use the control interface. Memory arguments
    /// can share one bundle by naming the same interface with the same data
    /// width. Each AXI stream has one binding. Names that collide only
    /// after sanitization are rejected.
    pub port: String,
    /// C type string (escaped on emission).
    pub ctype: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelXmlArgs {
    pub top_name: String,
    pub ports: Vec<KernelXmlPort>,
}

impl KernelXmlPort {
    fn interface(&self) -> &str {
        if !self.port.is_empty() {
            &self.port
        } else if self.category == PortCategory::Scalar {
            S_AXI_NAME
        } else {
            &self.name
        }
    }

    pub(crate) fn compiled_port(&self) -> Cow<'_, str> {
        match self.category {
            PortCategory::Register { .. } => S_AXI_NAME.into(),
            PortCategory::MAxi => {
                let base = tapa_ir::port::sanitize_array_name(self.interface());
                format!("{M_AXI_PREFIX}{base}").into()
            }
            _ => self.interface().into(),
        }
    }

    fn check_alias(&self, alias: &Self) -> Result<()> {
        if self.interface() != alias.interface() {
            return Err(XilinxError::KernelXml(format!(
                "M-AXI interfaces `{}` and `{}` both compile to `{}`",
                self.interface(),
                alias.interface(),
                self.compiled_port()
            )));
        }
        if self.width != alias.width {
            return Err(XilinxError::KernelXml(format!(
                "M-AXI interface `{}` has conflicting data widths: `{}` uses {} bits, `{}` uses {} bits",
                self.compiled_port(), self.name, self.width, alias.name, alias.width
            )));
        }
        Ok(())
    }
}

/// Group logical arguments by physical M-AXI port, retaining argument order.
/// Each bundle has one data width, one clock and one memory bank.
pub(crate) fn memory_interfaces(
    ports: &[KernelXmlPort],
) -> Result<HashMap<String, Vec<&KernelXmlPort>>> {
    let mut interfaces = HashMap::<_, Vec<&KernelXmlPort>>::new();
    for port in ports.iter().filter(|p| p.category == PortCategory::MAxi) {
        let name = port.compiled_port().into_owned();
        let aliases = interfaces.entry(name).or_default();
        if let Some(first) = aliases.first() {
            first.check_alias(port)?;
        }
        aliases.push(port);
    }
    Ok(interfaces)
}

fn xml_escape(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}

#[derive(askama::Template)]
#[template(path = "kernel.xml.j2", escape = "none")]
pub(crate) struct KernelAbi<'a> {
    name: &'a str,
    control_range: Option<u128>,
    args: Vec<XmlArg<'a>>,
    interfaces: Vec<usize>,
}

struct XmlArg<'a> {
    source: &'a KernelXmlPort,
    id: usize,
    port: Cow<'a, str>,
    axis: Option<(&'static str, u32)>,
    size_bytes: u64,
    offset_bytes: u64,
    host_size_bytes: u64,
}

impl XmlArg<'_> {
    fn is_mmap(&self) -> bool {
        self.source.category == PortCategory::MAxi
    }

    fn addr_qualifier(&self) -> u8 {
        match self.source.category {
            PortCategory::Scalar | PortCategory::Register { .. } => 0,
            PortCategory::MAxi => 1,
            PortCategory::IStream | PortCategory::OStream => 4,
        }
    }
}

pub(crate) fn project_kernel_xml(kernel: &KernelXmlArgs) -> Result<KernelAbi<'_>> {
    if kernel.ports.is_empty() {
        return Err(XilinxError::KernelXml(format!(
            "no ports supplied for kernel `{}`",
            kernel.top_name
        )));
    }

    let mut args = Vec::with_capacity(kernel.ports.len());
    // HLS starts after four control registers. Each host argument takes
    // its data words followed by one reserved word, including the last.
    let register_span = |size: u64| size + 4;
    let mut next = 0x10;
    let mut allocate = |size: u64| {
        let offset = next;
        next += register_span(size);
        offset
    };
    for (id, source) in kernel.ports.iter().enumerate() {
        let mut axis = None;
        let width = u64::from(source.width);
        let (size_bytes, host_size_bytes, offset_bytes) = match source.category {
            PortCategory::Scalar => {
                // HLS gives an 80-bit scalar three data words, but its host
                // object occupies a power of two bytes (16 for tapa::u<80>).
                let host_size = width.div_ceil(8).max(1).next_power_of_two();
                let size = width.div_ceil(32).max(1) * 4;
                (size, host_size, allocate(size))
            }
            PortCategory::MAxi => (8, 8, allocate(8)),
            PortCategory::Register { offset } => {
                let host_size = width / 8;
                let size = host_size.max(4);
                if offset.checked_add(size - 1).is_none() {
                    return Err(XilinxError::KernelXml(format!(
                        "control register `{}` at {offset:#x} ({size} bytes) exceeds u64",
                        source.name
                    )));
                }
                (size, host_size, offset)
            }
            PortCategory::IStream | PortCategory::OStream => {
                let mode = if source.category == PortCategory::IStream {
                    "read_only"
                } else {
                    "write_only"
                };
                let data_width = axis_data_width(source.width).ok_or_else(|| {
                    XilinxError::KernelXml(format!(
                        "byte-aligned AXI4-Stream width for `{}` ({} bits) exceeds u32",
                        source.name, source.width
                    ))
                })?;
                axis = Some((mode, data_width));
                (8, 8, 0)
            }
        };
        args.push(XmlArg {
            source,
            id,
            port: source.compiled_port(),
            axis,
            size_bytes,
            offset_bytes,
            host_size_bytes,
        });
    }
    // An explicit register can end at u64::MAX. Its byte count and
    // reserved word still have to fit in the XML range.
    let control_range = args
        .iter()
        .filter(|arg| arg.axis.is_none())
        .map(|arg| u128::from(arg.offset_bytes) + u128::from(register_span(arg.size_bytes)))
        .max()
        .map(|bytes| bytes.max(0x1000));
    // XML and Vivado declare each physical bus at its first argument.
    // Shared masters have separate address registers, but two streams
    // cannot share a single ready/valid handshake.
    let mut owners = HashMap::new();
    let mut interfaces = Vec::new();
    for arg in args
        .iter()
        .filter(|arg| arg.axis.is_some() || arg.is_mmap())
    {
        if control_range.is_some() && arg.port == S_AXI_NAME {
            return Err(XilinxError::KernelXml(format!(
                "stream argument {} `{}` shadows control port `{S_AXI_NAME}`",
                arg.id, arg.source.name
            )));
        }
        // Shared masters inherit the first declaration. A conflicting stream
        // names the immediately preceding binding in its diagnostic.
        let (first, previous) = owners.entry(arg.port.as_ref()).or_insert((arg, arg));
        if first.id == arg.id {
            interfaces.push(arg.id);
        } else if first.is_mmap() && arg.is_mmap() {
            first.source.check_alias(arg.source)?;
            *previous = arg;
        } else {
            return Err(XilinxError::KernelXml(format!(
                "physical port `{}` is bound to argument {} `{}` and argument {} `{}`; an AXI stream has one binding",
                arg.port, previous.id, previous.source.name, arg.id, arg.source.name
            )));
        }
    }
    Ok(KernelAbi {
        name: &kernel.top_name,
        control_range,
        args,
        interfaces,
    })
}

impl KernelAbi<'_> {
    fn interfaces(&self) -> impl Iterator<Item = &XmlArg<'_>> {
        self.interfaces.iter().map(|&id| &self.args[id])
    }

    pub(crate) fn xml(&self) -> Result<String> {
        askama::Template::render(self).map_err(|e| XilinxError::KernelXml(e.to_string()))
    }

    /// Associate each physical interface in the XML with `ap_clk` so `v++`
    /// can wire stream peers. Bus parameters follow the argument name even
    /// after a port override.
    pub(crate) fn bus_ifaces(&self, params: &[(String, Vec<(String, String)>)]) -> Result<String> {
        #[derive(askama::Template)]
        #[template(path = "bus_ifaces.tcl.j2", escape = "none")]
        struct Buses<'a> {
            abi: &'a KernelAbi<'a>,
            params: HashMap<&'a str, Vec<(&'a str, &'a str)>>,
        }
        let mut requested = HashMap::<_, Vec<_>>::new();
        for (name, pairs) in params {
            requested.entry(name).or_default().extend(pairs);
        }
        let mut buses = Buses {
            abi: self,
            params: HashMap::new(),
        };
        for arg in self.args.iter().filter(|arg| arg.is_mmap()) {
            let Some(values) = requested.get(&arg.source.name) else {
                continue;
            };
            let port = arg.port.as_ref();
            let merged = buses.params.entry(port).or_default();
            for (key, value) in values {
                if let Some((_, previous)) = merged.iter().find(|(k, _)| k == key) {
                    if previous != value {
                        return Err(XilinxError::KernelXml(format!(
                            "M-AXI interface `{port}` has conflicting `{key}` values `{previous}` and `{value}`"
                        )));
                    }
                } else {
                    merged.push((key, value));
                }
            }
        }
        askama::Template::render(&buses).map_err(|e| XilinxError::Template(e.to_string()))
    }

    /// SLASH uses argument names as both JSON keys and register prefixes.
    /// Preserve the physical memory label when a scalar and lane coincide.
    fn slash_args(&self) -> Result<impl Iterator<Item = (&XmlArg<'_>, String)>> {
        let mut owners = HashMap::new();
        for arg in &self.args {
            if arg.axis.is_some() || !matches!(arg.size_bytes, 4 | 8) {
                return Err(XilinxError::KernelXml(
                    "SLASH packaging requires an ap_ctrl_hs kernel with only 32- or 64-bit \
                     scalar and mmap arguments"
                        .into(),
                ));
            }
            let owner = owners.entry(arg.source.name.as_str()).or_insert(arg.id);
            if arg.is_mmap() {
                *owner = arg.id;
            }
        }
        Ok(self.args.iter().map(move |arg| {
            let mut label = arg.source.name.clone();
            if owners[label.as_str()] != arg.id {
                label = format!("tapa_arg_{}", arg.id);
                while owners.contains_key(label.as_str()) {
                    label.push('_');
                }
            }
            (arg, label)
        }))
    }

    pub(crate) fn slash_registers_and_hls_data(&self) -> Result<(String, String)> {
        let mut entries = String::from("{CTRL 0} {GIER 4} {IP_IER 8} {IP_ISR 12}");
        let mut metadata = serde_json::Map::new();
        for (arg, label) in self.slash_args()? {
            let mut refs = Vec::new();
            for word in 0..arg.size_bytes / 4 {
                let name = format!("{label}_{word}");
                let offset = arg.offset_bytes + word * 4;
                write!(entries, " {{{name} {offset}}}").expect("write String");
                refs.push(serde_json::json!({
                    "type": "register",
                    "interface": S_AXI_NAME,
                    "name": name,
                    "usage": if arg.is_mmap() { "address" } else { "data" },
                }));
            }
            if arg.is_mmap() {
                refs.push(serde_json::json!({
                    "type": "interface",
                    "interface": arg.port,
                }));
            }
            metadata.insert(
                label,
                serde_json::json!({
                    "index": arg.id,
                    "srcType": arg.source.ctype,
                    "srcSize": arg.host_size_bytes * 8,
                    "hwRefs": refs,
                }),
            );
        }
        let mut json = serde_json::to_string_pretty(&serde_json::json!({ "Args": metadata }))?;
        json.push('\n');
        let registers = format!(
            "set tapa_control_block [ipx::get_address_blocks reg0 -of_objects \
             [ipx::get_memory_maps {S_AXI_NAME} -of_objects [ipx::current_core]]]\n\
             foreach tapa_register_entry {{{entries}}} {{\n\
             \x20 lassign $tapa_register_entry tapa_register_name tapa_register_offset\n\
             \x20 set tapa_register [ipx::add_register $tapa_register_name $tapa_control_block]\n\
             \x20 set_property address_offset $tapa_register_offset $tapa_register\n\
             \x20 set_property display_name $tapa_register_name $tapa_register\n\
             \x20 set_property size 32 $tapa_register\n\
             \x20 set_property access read-write $tapa_register\n\
             }}\n"
        );
        Ok((registers, json))
    }
}

pub fn emit_kernel_xml(args: &KernelXmlArgs) -> Result<String> {
    project_kernel_xml(args)?.xml()
}

/// Render the SLASH IP-XACT register map from the kernel.xml ABI projection.
pub fn render_slash_registers(args: &KernelXmlArgs) -> Result<String> {
    let (registers, _) = project_kernel_xml(args)?.slash_registers_and_hls_data()?;
    Ok(registers)
}

/// Emit slashkit's argument metadata from the same ABI as kernel.xml.
pub fn emit_slash_hls_data(args: &KernelXmlArgs) -> Result<String> {
    let (_, data) = project_kernel_xml(args)?.slash_registers_and_hls_data()?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ports_rejected() {
        let args = KernelXmlArgs {
            top_name: "k".into(),
            ports: vec![],
        };
        let err = emit_kernel_xml(&args).unwrap_err();
        assert!(matches!(err, XilinxError::KernelXml(_)));
    }

    #[test]
    fn mmap_port_produces_m_axi_prefix() {
        let mut args = KernelXmlArgs {
            top_name: "k".into(),
            ports: vec![KernelXmlPort {
                name: "a".into(),
                category: PortCategory::MAxi,
                width: 512,
                port: String::new(),
                ctype: "int*".into(),
            }],
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("<port name=\"m_axi_a\""));
        assert!(xml.contains("hwControlProtocol=\"ap_ctrl_hs\""));
        assert!(xml.contains("<port name=\"s_axi_control\""));
        assert!(xml.contains("dataWidth=\"512\""));

        args.ports.push(KernelXmlPort {
            name: "q".into(),
            category: PortCategory::IStream,
            width: 32,
            port: "m_axi_b".into(),
            ctype: "tapa::istream<int>".into(),
        });
        emit_kernel_xml(&args).expect("distinct physical interfaces");
        for collision in ["m_axi_a", S_AXI_NAME] {
            args.ports[1].port = collision.into();
            let error = emit_kernel_xml(&args).expect_err("stream aliases an addressable bus");
            assert!(error.to_string().contains(collision), "{error}");
        }
    }

    #[test]
    fn streams_emit_axis_port_and_no_s_axi() {
        let mut args = KernelXmlArgs {
            top_name: "k".into(),
            ports: vec![
                KernelXmlPort {
                    name: "i0".into(),
                    category: PortCategory::IStream,
                    width: 17,
                    port: "input_bus".into(),
                    ctype: "tapa::istream<int>".into(),
                },
                KernelXmlPort {
                    name: "o0".into(),
                    category: PortCategory::OStream,
                    width: 544,
                    port: String::new(),
                    ctype: "tapa::ostream<int>".into(),
                },
            ],
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("mode=\"read_only\""));
        assert!(xml.contains("mode=\"write_only\""));
        assert!(xml.contains("hwControlProtocol=\"ap_ctrl_none\""));
        assert!(!xml.contains("s_axi_control"));
        assert!(xml.contains("<port name=\"input_bus\" mode=\"read_only\""));
        assert!(xml.contains("id=\"0\" port=\"input_bus\""));
        let tcl = project_kernel_xml(&args).unwrap().bus_ifaces(&[]).unwrap();
        assert!(tcl.contains("-busif input_bus -clock ap_clk"));
        assert!(tcl.contains("-busif o0 -clock ap_clk"));
        assert!(!tcl.contains("s_axi_control"));
        assert!(xml.contains("dataWidth=\"24\""));
        assert!(xml.contains("dataWidth=\"544\""));

        args.ports.push(KernelXmlPort {
            name: "i1".into(),
            width: 24, // same byte-aligned width and direction
            ..args.ports[0].clone()
        });
        let error = emit_kernel_xml(&args).expect_err("one physical handshake");
        let message = error.to_string();
        for label in ["input_bus", "argument 0 `i0`", "argument 2 `i1`"] {
            assert!(message.contains(label), "{error}");
        }
        args.ports.pop();

        args.ports[1].width = u32::MAX - 7;
        assert!(emit_kernel_xml(&args)
            .unwrap()
            .contains("dataWidth=\"4294967288\""));
        args.ports[1].width += 1;
        let error = emit_kernel_xml(&args).unwrap_err().to_string();
        assert!(
            error.contains("o0") && error.contains("exceeds u32"),
            "{error}"
        );
    }

    #[test]
    fn ctype_is_xml_escaped() {
        let args = KernelXmlArgs {
            top_name: "k".into(),
            ports: vec![KernelXmlPort {
                name: "x".into(),
                category: PortCategory::Scalar,
                width: 32,
                port: String::new(),
                ctype: "std::vector<int> &".into(),
            }],
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("std::vector&lt;int&gt; &amp;"));
    }

    /// The register map Vitis HLS 2025.2 synthesized for `Scalars(mmap<uint64_t>
    /// result, tapa::u<80> a, int b, tapa::u<12> c, long long d, tapa::i<12> e,
    /// tapa::i<80> f)`: each argument gets ceil(W/32) data words and then one
    /// control word. kernel.xml must place every argument where HLS did, or
    /// the host writes later arguments into the wrong registers; sizing a
    /// scalar by its object (`tapa::u<80>` occupies 128 bits) put `b` at 0x30.
    #[test]
    fn scalar_registers_follow_the_hls_register_map() {
        let hls = include_str!("../../testdata/xilinx/real/scalars_control_s_axi.v");
        let port = |name: &str, category, width, ctype: &str| KernelXmlPort {
            name: name.into(),
            category,
            width,
            port: String::new(),
            ctype: ctype.into(),
        };
        let args = KernelXmlArgs {
            top_name: "Scalars".into(),
            ports: vec![
                port("result", PortCategory::MAxi, 64, "uint64_t*"),
                port("a", PortCategory::Scalar, 80, "tapa::u<80>"),
                port("b", PortCategory::Scalar, 32, "int"),
                port("c", PortCategory::Scalar, 12, "tapa::u<12>"),
                port("d", PortCategory::Scalar, 64, "long long"),
                port("e", PortCategory::Scalar, 12, "tapa::i<12>"),
                port("f", PortCategory::Scalar, 80, "tapa::i<80>"),
            ],
        };
        let xml_args = project_kernel_xml(&args).expect("project").args;
        let offsets = tapa_protocol::control_register_offsets(hls);
        for arg in &xml_args {
            let data = if arg.is_mmap() {
                format!("{}_offset", arg.source.name)
            } else {
                arg.source.name.clone()
            };
            assert_eq!(
                Some(&u32::try_from(arg.offset_bytes).expect("offset")),
                offsets.get(&data),
                "offset of `{}`",
                arg.source.name
            );
            // The address `localparam`s: `ADDR_<NAME>_DATA_<k> = 7'h1c,`.
            let prefix = format!("ADDR_{}_DATA_", data.to_uppercase());
            let words = hls
                .lines()
                .filter_map(|line| line.split_once('='))
                .filter(|(name, value)| {
                    name.trim()
                        .strip_prefix(&prefix)
                        .is_some_and(|k| k.chars().all(|c| c.is_ascii_digit()))
                        && !value.starts_with('=')
                })
                .count();
            assert_eq!(
                arg.size_bytes,
                u64::try_from(words * 4).expect("size"),
                "data words of `{}`",
                arg.source.name
            );
        }
        let host_sizes: Vec<u64> = xml_args.iter().map(|arg| arg.host_size_bytes).collect();
        assert_eq!(host_sizes, [8, 16, 4, 2, 8, 2, 16]);

        // Vitis HLS 2025.2 places the final pointer at 0xff4 and 0x1090,
        // respectively, with one reserved word after its two data words.
        for (tail, range) in [(&[832][..], "0x1000"), (&[1024, 1024], "0x109c")] {
            let mut kernel = KernelXmlArgs {
                top_name: "Registers".into(),
                ports: Vec::new(),
            };
            for (i, &bits) in [1024; 30].iter().chain(tail).enumerate() {
                let ty = format!("ap_uint<{bits}>");
                let scalar = port(&format!("x{i}"), PortCategory::Scalar, bits, &ty);
                kernel.ports.push(scalar);
            }
            kernel
                .ports
                .push(port("out", PortCategory::MAxi, 32, "int*"));
            let xml = emit_kernel_xml(&kernel).unwrap();
            assert!(xml.contains(&format!("mode=\"slave\" range=\"{range}\"")));
        }
    }

    #[test]
    fn scalar_port_generates_s_axi_control_and_offset() {
        let args = KernelXmlArgs {
            top_name: "k".into(),
            ports: vec![KernelXmlPort {
                name: "n".into(),
                category: PortCategory::Scalar,
                width: 32,
                port: String::new(),
                ctype: "int".into(),
            }],
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("<port name=\"s_axi_control\""));
        assert!(xml.contains("addressQualifier=\"0\""));
        assert!(xml.contains("port=\"s_axi_control\""));
        assert!(xml.contains("hwControlProtocol=\"ap_ctrl_hs\""));
        assert!(xml.contains("size=\"0x4\""));
        assert!(xml.contains("offset=\"0x10\""));
    }

    #[test]
    fn mixed_ports_produce_correct_qualifiers() {
        let args = KernelXmlArgs {
            top_name: "mix".into(),
            ports: vec![
                KernelXmlPort {
                    name: "a".into(),
                    category: PortCategory::Scalar,
                    width: 64,
                    port: String::new(),
                    ctype: "long".into(),
                },
                KernelXmlPort {
                    name: "b".into(),
                    category: PortCategory::MAxi,
                    width: 512,
                    port: String::new(),
                    ctype: "void*".into(),
                },
                KernelXmlPort {
                    name: "c".into(),
                    category: PortCategory::IStream,
                    width: 32,
                    port: String::new(),
                    ctype: "tapa::istream<int>".into(),
                },
            ],
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("addressQualifier=\"0\""));
        assert!(xml.contains("addressQualifier=\"1\""));
        assert!(xml.contains("addressQualifier=\"4\""));
        assert!(xml.contains("port=\"m_axi_b\""));
        assert!(xml.contains("mode=\"read_only\""));
    }

    #[test]
    fn xml_escape_uses_quick_xml() {
        assert_eq!(xml_escape("&"), "&amp;");
        assert_eq!(xml_escape("<"), "&lt;");
        assert_eq!(xml_escape(">"), "&gt;");
        assert_eq!(xml_escape("\""), "&quot;");
        assert_eq!(xml_escape("a & b"), "a &amp; b");
    }

    fn slash_test_args() -> KernelXmlArgs {
        KernelXmlArgs {
            top_name: "vadd".into(),
            ports: vec![
                KernelXmlPort {
                    name: "a".into(),
                    category: PortCategory::MAxi,
                    width: 64,
                    port: String::new(),
                    ctype: "const int*".into(),
                },
                KernelXmlPort {
                    name: "n".into(),
                    category: PortCategory::Scalar,
                    width: 64,
                    port: String::new(),
                    ctype: "uint64_t".into(),
                },
            ],
        }
    }

    #[test]
    fn control_registers_must_fit_at_their_explicit_offset() {
        let mut args = slash_test_args();
        args.ports[1].category = PortCategory::Register { offset: 0xff8 };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("mode=\"slave\" range=\"0x1004\""));

        args.ports[1].category = PortCategory::Register {
            offset: u64::MAX - 7,
        };
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("mode=\"slave\" range=\"0x10000000000000004\""));
        let registers = render_slash_registers(&args).unwrap();
        assert!(registers.contains(&format!("{{n_1 {}}}", u64::MAX - 3)));

        args.ports[1].category = PortCategory::Register {
            offset: u64::MAX - 3,
        };
        let error = render_slash_registers(&args).unwrap_err().to_string();
        assert!(error.contains("control register `n`"), "{error}");
        assert!(error.contains("exceeds u64"), "{error}");
        assert_eq!(emit_kernel_xml(&args).unwrap_err().to_string(), error);
        assert_eq!(emit_slash_hls_data(&args).unwrap_err().to_string(), error);
    }

    #[test]
    fn slash_labels_distinguish_a_scalar_from_a_memory_lane() {
        let mut args = slash_test_args();
        args.ports[0].name = "x_0".into();
        args.ports[1].name = "x_0".into();
        args.ports.push(KernelXmlPort {
            name: "tapa_arg_1".into(),
            ..args.ports[1].clone()
        });
        let (registers, json) = project_kernel_xml(&args)
            .unwrap()
            .slash_registers_and_hls_data()
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(&json).unwrap();
        let labels = data["Args"].as_object().unwrap();
        assert_eq!(labels.len(), 3);
        assert_eq!(labels["x_0"]["index"], 0);
        assert_eq!(labels["tapa_arg_1"]["index"], 2);
        for arg in labels.values() {
            let id = arg["index"].as_u64().unwrap();
            let register = arg["hwRefs"][0]["name"].as_str().unwrap();
            assert!(registers.contains(&format!("{{{register} {}}}", 16 + 12 * id)));
        }
    }

    #[test]
    fn slash_registers_and_hls_data_share_the_kernel_xml_abi() {
        let args = slash_test_args();
        let xml = emit_kernel_xml(&args).unwrap();
        assert!(xml.contains("name=\"a\" addressQualifier=\"1\" id=\"0\""));
        assert!(xml.contains("size=\"0x8\" offset=\"0x10\""));
        assert!(xml.contains("name=\"n\" addressQualifier=\"0\" id=\"1\""));
        assert!(xml.contains("size=\"0x8\" offset=\"0x1c\""));

        let registers = render_slash_registers(&args).unwrap();
        for entry in [
            "{CTRL 0}",
            "{GIER 4}",
            "{IP_IER 8}",
            "{IP_ISR 12}",
            "{a_0 16}",
            "{a_1 20}",
            "{n_0 28}",
            "{n_1 32}",
        ] {
            assert!(registers.contains(entry), "missing {entry}: {registers}");
        }
        assert!(registers.contains("ipx::add_register"));
        assert!(registers.contains("set_property display_name $tapa_register_name"));
        assert!(registers.contains("set_property size 32"));

        let data: serde_json::Value =
            serde_json::from_str(&emit_slash_hls_data(&args).unwrap()).unwrap();
        assert_eq!(data["Args"]["a"]["index"], 0);
        assert_eq!(data["Args"]["a"]["srcType"], "const int*");
        assert_eq!(data["Args"]["a"]["srcSize"], 64);
        assert_eq!(
            data["Args"]["a"]["hwRefs"],
            serde_json::json!([
                {"type":"register", "interface":"s_axi_control", "name":"a_0", "usage":"address"},
                {"type":"register", "interface":"s_axi_control", "name":"a_1", "usage":"address"},
                {"type":"interface", "interface":"m_axi_a"}
            ])
        );
        assert_eq!(data["Args"]["n"]["index"], 1);
        assert_eq!(data["Args"]["n"]["srcType"], "uint64_t");
        assert_eq!(data["Args"]["n"]["srcSize"], 64);
        assert_eq!(
            data["Args"]["n"]["hwRefs"],
            serde_json::json!([
                {"type":"register", "interface":"s_axi_control", "name":"n_0", "usage":"data"},
                {"type":"register", "interface":"s_axi_control", "name":"n_1", "usage":"data"}
            ])
        );
    }
}
