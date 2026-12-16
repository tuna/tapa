use regex_lite::{Captures, Regex};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::error::Result;
use crate::metadata::KernelSpec;
use crate::tb::{Backend, MmapBus};

/// The memory model advances by the transfer size and retires writes on
/// WLAST. Do not require burst-type pins or AWLEN on a custom master.
pub(super) fn axi_signals() -> impl Iterator<Item = &'static tapa_protocol::AxiPort> {
    tapa_protocol::m_axi_compact_ports()
        .filter(|pin| !matches!(pin.suffix, "_AWLEN" | "_ARBURST" | "_AWBURST"))
}

impl MmapBus<'_> {
    pub(super) fn cpp_memory(&self) -> String {
        self.select(
            |base| format!("0x{base:016x}ULL"),
            |arg| format!("mem_{}", arg.ident),
        )
    }
}

pub struct VerilatorTbGenerator<'a> {
    spec: &'a KernelSpec,
    base_addresses: &'a HashMap<String, u64>,
    scalar_values: &'a HashMap<u32, Vec<u8>>,
}

impl<'a> VerilatorTbGenerator<'a> {
    pub fn new(
        spec: &'a KernelSpec,
        base_addresses: &'a HashMap<String, u64>,
        scalar_values: &'a HashMap<u32, Vec<u8>>,
    ) -> Self {
        Self {
            spec,
            base_addresses,
            scalar_values,
        }
    }

    pub fn render_tb(&self) -> Result<String> {
        self.render(&HashMap::new(), None)
    }

    fn render(&self, pins: &HashMap<String, &str>, width: Option<u32>) -> Result<String> {
        Backend::Verilator(pins, width).render(self.spec, self.base_addresses, self.scalar_values)
    }

    /// `--cc` emits the top's C++ header. Use the elaborated control
    /// address width and actual member spelling for each renamed pin.
    pub(crate) fn bind_header(&self, header: &str) -> Result<Option<String>> {
        static PORT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?m)^\s*VL_(?:IN|OUT|INOUT)(?:[0-9]+|W)?\(\s*&?(\w+)\s*,").unwrap()
        });
        static ESCAPE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("__0([[:xdigit:]]{2})").unwrap());
        let mut pins = HashMap::new();
        let mut width = None;
        for decl in PORT.captures_iter(header) {
            let member = decl.get(1).unwrap().as_str();
            if member == "s_axi_control_AWADDR" {
                // The first two numbers after the member are its packed bounds.
                let mut bounds = header[decl.get(0).unwrap().end()..].split([',', ')']);
                let mut index = || bounds.next()?.trim().parse::<i32>().ok();
                width = index()
                    .zip(index())
                    .and_then(|(a, b)| a.abs_diff(b).checked_add(1));
            }
            if !member.contains("__") {
                continue;
            }
            // Keywords receive __SYM__. Escaped identifier bytes (including
            // the second underscore of a pair) use __0 followed by two hex digits.
            let name = member.strip_prefix("__SYM__").unwrap_or(member);
            let raw = ESCAPE.replace_all(name, |cap: &Captures<'_>| {
                char::from(u8::from_str_radix(&cap[1], 16).unwrap()).to_string()
            });
            if raw != member {
                pins.insert(raw.into_owned(), member);
            }
        }
        (!pins.is_empty() || width.is_some())
            .then(|| self.render(&pins, width))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{ArgKind, ArgSpec, Mode};

    #[test]
    fn header_selects_actual_pins_without_changing_the_host_buffer_name() {
        let memory = ArgKind::Mmap {
            data_width: 64,
            addr_width: 64,
        };
        let scalar = ArgKind::Scalar { width: 32 };
        let args = vec![
            ArgSpec::new(0, "chan[0]".into(), memory),
            ArgSpec::new(1, "class".into(), scalar.clone()),
            ArgSpec::new(2, "a.b".into(), scalar.clone()),
            ArgSpec::new(3, "a_b".into(), scalar),
        ];
        let spec = KernelSpec::new("Top".into(), Mode::Hls, args);
        let tb = VerilatorTbGenerator::new(&spec, &HashMap::new(), &HashMap::new())
            .bind_header(
                "VL_OUT64(&m_axi_chan__05b0__05d_ARADDR,63,0);
                VL_IN64(&chan__05b0__05d_offset,63,0);
                VL_IN(&__SYM__class,31,0);
                VL_IN(&a__02eb,31,0);
                VL_IN(&a_b,31,0);",
            )
            .unwrap()
            .expect("renamed members");
        for pin in [
            "m_axi_chan__05b0__05d_ARADDR",
            "chan__05b0__05d_offset",
            "__SYM__class",
            "a__02eb",
            "a_b",
        ] {
            assert!(tb.contains(&format!("dut->{pin}")), "missing {pin}");
        }
        assert!(tb.contains(r#"mem_chan_0.attach("chan[0]")"#));
    }

    #[test]
    fn control_write_address_does_not_truncate_large_offsets() {
        let value = ArgSpec::new(0, "value".to_owned(), ArgKind::Scalar { width: 32 });
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![value]);
        spec.scalar_register_map.insert("value".into(), 0x100);
        let base_addresses = HashMap::new();
        let scalar_values = HashMap::from([(0, vec![0; 4])]);
        let generator = VerilatorTbGenerator::new(&spec, &base_addresses, &scalar_values);
        let tb = generator.render_tb().expect("render testbench");

        assert!(tb.contains("static void ctrl_write(uint32_t addr"));
        assert!(tb.contains("ctrl_write(0x100"));
        let pin =
            |bounds| generator.bind_header(&format!("VL_IN16(&s_axi_control_AWADDR,{bounds});"));
        pin("8,0").unwrap();
        pin("0,8").unwrap();
        assert_eq!(pin("7,0").unwrap().as_deref(), Some(tb.as_str()));
    }
}
