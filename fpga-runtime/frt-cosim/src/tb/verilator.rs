use regex_lite::{Captures, Regex};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::context::CosimContext;
use crate::error::Result;
use crate::metadata::KernelSpec;
use crate::tb::Backend;

#[derive(Default)]
pub(super) struct Header<'a> {
    pub(super) renamed: HashMap<String, &'a str>,
    pub(super) write: Option<u32>,
    pub(super) read: Option<u32>,
}

pub fn render_tb(spec: &KernelSpec, ctx: &CosimContext) -> Result<String> {
    Backend::Verilator(&Header::default()).render(spec, ctx)
}

/// `--cc` emits the top's C++ header. Use the elaborated control
/// address width and actual member spelling for each renamed pin.
pub(crate) fn bind_header(
    spec: &KernelSpec,
    ctx: &CosimContext,
    header: &str,
) -> Result<Option<String>> {
    static PORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*VL_(?:IN|OUT|INOUT)(?:[0-9]+|W)?\(\s*&?(\w+)\s*,").unwrap()
    });
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new("__0([[:xdigit:]]{2})").unwrap());
    let mut pins = Header::default();
    for decl in PORT.captures_iter(header) {
        let member = decl.get(1).unwrap().as_str();
        let address = match member {
            "s_axi_control_AWADDR" => Some(&mut pins.write),
            "s_axi_control_ARADDR" => Some(&mut pins.read),
            _ => None,
        };
        if let Some(width) = address {
            // The first two numbers after the member are its packed bounds.
            let mut bounds = header[decl.get(0).unwrap().end()..].split([',', ')']);
            let mut index = || bounds.next()?.trim().parse::<i32>().ok();
            *width = index()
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
            pins.renamed.insert(raw.into_owned(), member);
        }
    }
    (!pins.renamed.is_empty() || pins.write.is_some() || pins.read.is_some())
        .then(|| Backend::Verilator(&pins).render(spec, ctx))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{mmap, scalar};
    use crate::metadata::Mode;

    #[test]
    fn header_selects_actual_pins_without_changing_the_host_buffer_name() {
        let args = vec![
            mmap(0, "chan[0]", 64),
            scalar(1, "class", 32),
            scalar(2, "a.b", 32),
            scalar(3, "a_b", 32),
            // Bare bus names can include a Verilator escape too.
            mmap(4, "a__0", 64),
        ];
        let spec = KernelSpec::new("Top".into(), Mode::Hls, args);
        let tb = bind_header(
            &spec,
            &CosimContext::default(),
            "VL_OUT64(&m_axi_chan__05b0__05d_ARADDR,63,0);
                VL_IN64(&chan__05b0__05d_offset,63,0);
                VL_IN(&__SYM__class,31,0);
                VL_IN(&a__02eb,31,0);
                VL_IN(&a_b,31,0);
                VL_IN64(&m_axi_a___05F0_ARADDR,63,0);",
        )
        .unwrap()
        .expect("renamed members");
        for pin in [
            "m_axi_chan__05b0__05d_ARADDR",
            "chan__05b0__05d_offset",
            "__SYM__class",
            "a__02eb",
            "a_b",
            "m_axi_a___05F0_ARADDR",
        ] {
            assert!(tb.contains(&format!("dut->{pin}")), "missing {pin}");
        }
        assert!(tb.contains(r#"mem_chan_0.attach("chan[0]")"#));
    }

    #[test]
    fn control_write_address_does_not_truncate_large_offsets() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![scalar(0, "value", 32)]);
        spec.args[0].register = crate::metadata::Register::Decoded(0x100);
        let mut ctx = CosimContext::default();
        ctx.scalars.insert(0, vec![0; 4]);
        let tb = render_tb(&spec, &ctx).expect("render testbench");

        assert!(tb.contains("static void ctrl_write(uint32_t addr"));
        assert!(tb.contains("ctrl_write(0x100"));
        let pin = |bounds| {
            bind_header(
                &spec,
                &ctx,
                &format!("VL_IN16(&s_axi_control_AWADDR,{bounds});"),
            )
        };
        for bounds in ["8,0", "0,8", "4,-4"] {
            assert_eq!(pin(bounds).unwrap().as_deref(), Some(tb.as_str()));
        }
        let error = pin("7,0").unwrap_err().to_string();
        assert!(
            error.contains("8 bits") && error.contains("require 9 bits"),
            "{error}"
        );
    }
}
