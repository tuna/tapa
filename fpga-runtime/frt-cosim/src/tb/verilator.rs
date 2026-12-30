use askama::Template;
use regex_lite::{Captures, Regex};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::context::CosimContext;
use crate::error::Result;
use crate::metadata::KernelSpec;
use crate::tb::{Backend, Pin, PortDir};

#[derive(Default)]
pub(super) struct Header<'a> {
    pub(super) ports: HashMap<Cow<'a, str>, (usize, Option<PortDir>)>,
}

impl Header<'_> {
    pub(super) fn pin(&self, name: &str) -> Option<Pin<'_>> {
        let (name, &(bits, direction)) = self.ports.get_key_value(name)?;
        Some(Pin {
            name,
            bits: Some(bits),
            direction,
        })
    }

    pub(super) fn width(&self, name: &str) -> Option<u32> {
        u32::try_from(self.pin(name)?.bits?).ok()
    }
}

/// Select `top` in the `SystemVerilog` wrapper and compile the C++ driver
/// to drive its clock. Both backends use the same AXI-Lite, memory
/// and stream models.
#[derive(Debug, PartialEq, Eq)]
pub struct Testbench {
    pub top: String,
    pub wrapper: String,
    pub driver: String,
}

fn render(tb: &super::Testbench<'_>) -> askama::Result<Testbench> {
    Ok(Testbench {
        top: tb.module.clone(),
        wrapper: tb.as_wrapper().render()?,
        driver: tb.as_driver().render()?,
    })
}

/// Render from the packaged RTL without running Verilator.
pub fn render_tb(spec: &KernelSpec, ctx: &CosimContext) -> Result<Testbench> {
    Backend::Verilator(&Header::default()).render(spec, ctx, render)
}

/// Read elaborated port widths and spellings from the top header emitted by `--cc`.
pub(crate) fn bind_header(
    spec: &KernelSpec,
    ctx: &CosimContext,
    header: &str,
) -> Result<Testbench> {
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new("__0([[:xdigit:]]{2})").unwrap());
    let mut pins = Header::default();
    let ports = header.match_indices("VL_").filter_map(|(at, _)| {
        if !header[..at].rsplit('\n').next()?.trim().is_empty() {
            return None;
        }
        let (kind, args) = header[at..].split_once('(')?;
        let op = kind
            .strip_suffix('W')
            .unwrap_or_else(|| kind.trim_end_matches(|c: char| c.is_ascii_digit()));
        let direction = match op {
            "VL_IN" => Some(PortDir::Input),
            "VL_OUT" => Some(PortDir::Output),
            "VL_INOUT" => None,
            _ => return None,
        };
        let (member, bounds) = args.split_once(',')?;
        let member = member.trim();
        let member = member.strip_prefix('&').unwrap_or(member);
        tapa_ir::port::is_ascii_identifier(member).then_some((member, bounds, direction))
    });
    for (member, bounds, direction) in ports {
        // The first two numbers after the member are its packed bounds.
        let mut bounds = bounds.split([',', ')']);
        let mut index = || bounds.next()?.trim().parse::<i32>().ok();
        if let Some(bits) = index()
            .zip(index())
            .and_then(|(a, b)| a.abs_diff(b).checked_add(1))
        {
            // The wrapper uses Verilog names. Decode each C++ spelling
            // once, including keywords and escaped punctuation.
            let name = member.strip_prefix("__SYM__").unwrap_or(member);
            let raw = ESCAPE.replace_all(name, |cap: &Captures<'_>| {
                char::from(u8::from_str_radix(&cap[1], 16).unwrap()).to_string()
            });
            pins.ports.insert(raw, (bits as usize, direction));
        }
    }
    Backend::Verilator(&pins).render(spec, ctx, render)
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
        let bind = |src: &str| bind_header(&spec, &CosimContext::default(), src);
        let header = "VL_OUT16(&m_axi_chan__05b0__05d_ARADDR,11,0);
                VL_IN64(&chan__05b0__05d_offset,63,0);
                VL_IN(&__SYM__class,31,0);
                VL_IN(&a__02eb,31,0);
                VL_IN(&a_b,31,0);
                VL_OUT64(&m_axi_a___05F0_ARADDR,63,0);
                VL_IN8(&m_axi_chan__05b0__05d_BID,2,0);
                VL_OUT8(&m_axi_chan__05b0__05d_WLAST,0,0);
                VL_OUT8(&m_axi_chan__05b0__05d_AWID,2,0);";
        let tb = bind(header).unwrap();
        let reversed = bind(&header.replace("VL_OUT64", "VL_IN64")).unwrap_err();
        assert!(
            reversed.to_string().contains("wrong direction"),
            "{reversed}"
        );
        let mut ctx = CosimContext::new(&spec).unwrap();
        ctx.buffers.get_mut("chan[0]").unwrap().base_addr = 0xff0;
        ctx.resize_buffer("chan[0]", 16).unwrap();
        bind_header(&spec, &ctx, header).unwrap();
        ctx.resize_buffer("chan[0]", 17).unwrap();
        let error = bind_header(&spec, &ctx, header).unwrap_err().to_string();
        assert!(
            error.contains("m_axi_chan[0]_ARADDR") && error.contains("0x1000"),
            "{error}"
        );
        let wide = bind(&header.replace("_WLAST,0", "_WLAST,1")).unwrap_err();
        assert!(wide.to_string().contains("m_axi_chan[0]_WLAST"), "{wide}");
        let error = bind(&header.replace("_BID,2", "_BID,1")).unwrap_err();
        assert!(
            error.to_string().contains("conflicting ID widths"),
            "{error}"
        );
        // The wrapper and the width checks use the same Verilog names.
        for pin in [
            r"\m_axi_chan[0]_ARADDR ",
            r"\chan[0]_offset ",
            r".\class ",
            r".\a.b ",
            r".\a_b ",
            "TAPA_COSIM_ACTIVE(m_axi_a__0, 4)",
        ] {
            assert!(tb.wrapper.contains(pin), "missing {pin}");
        }
        assert!(tb.wrapper.contains(r#"tapa_axi_bind("chan[0]", 0,"#));
    }

    #[test]
    fn xml_payloads_must_fit_the_elaborated_pins_even_inside_padded_storage() {
        use crate::fixtures::stream32;
        use crate::metadata::{Register, StreamDir};

        let args = vec![mmap(0, "a", 96), stream32(1, "q", StreamDir::In, 2)];
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, args);
        spec.args[0].register = Register::Decoded(0x10);
        let bind = |src: &str| bind_header(&spec, &CosimContext::default(), src);
        bind("VL_INW(&m_axi_a_RDATA,127,0,4);").unwrap();
        for (pin, header) in [
            ("m_axi_a_RDATA", "VL_INW(&m_axi_a_RDATA,94,0,3);"),
            ("m_axi_a_WDATA", "VL_OUTW(&m_axi_a_WDATA,94,0,3);"),
            ("m_axi_a_WSTRB", "VL_OUT16(&m_axi_a_WSTRB,10,0);"),
            ("q_TDATA", "VL_IN(&q_TDATA,30,0);"),
            ("q_TREADY", "VL_IN8(&q_TREADY,0,0);"),
        ] {
            let error = bind(header).unwrap_err();
            assert!(error.to_string().contains(pin), "{error}");
        }
    }

    #[test]
    fn control_write_address_does_not_truncate_large_offsets() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![scalar(0, "value", 32)]);
        spec.args[0].register = crate::metadata::Register::Decoded(0x100);
        let mut ctx = CosimContext::default();
        ctx.scalars.insert(0, vec![0; 4]);
        let tb = render_tb(&spec, &ctx).expect("render testbench");

        assert!(tb.wrapper.contains("reg [8:0] s_axi_control_AWADDR"));
        assert!(tb.wrapper.contains("{ 9'h100, 32'h00000000 }"));
        let pin = |bounds| {
            bind_header(
                &spec,
                &ctx,
                &format!("VL_IN16(&s_axi_control_AWADDR,{bounds});"),
            )
        };
        for bounds in ["8,0", "0,8", "4,-4"] {
            assert_eq!(pin(bounds).unwrap(), tb);
        }
        let error = pin("7,0").unwrap_err().to_string();
        assert!(
            error.contains("8 bits") && error.contains("require 9 bits"),
            "{error}"
        );
    }
}
