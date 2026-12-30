use askama::Template;
use std::fmt;
use std::path::{Path, PathBuf};
use tapa_protocol::{AxiPort, AxiWidth, AXI_ADDR_WIDTH};

use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::{names, simulated, Dut};

impl super::Testbench<'_> {
    // All imports of one DPI function must have identical signatures.
    // Transfer only the active prefix at the low end of the packed vector.
    pub(super) fn max_axi_bytes(&self) -> usize {
        self.buses.iter().map(|b| b.bytes).max().unwrap()
    }

    pub(super) fn max_frame_bits(&self) -> usize {
        let streams = self.args.inputs.iter().chain(&self.args.outputs);
        let payload = streams.map(|stream| stream.width_bytes).max().unwrap();
        8 * (payload + 1)
    }
}

/// A bare bus uses the active macro, plus any declared waveform
/// outputs. A complete bare bus needs only the full macro.
pub(super) fn explicit_pins(dut: &Dut, bus: &str) -> Option<Vec<&'static AxiPort>> {
    use tapa_protocol::m_axi_ports;

    let escaped = names::axi_prefix(bus).is_none();
    let mut name = bus.to_owned();
    let mut declared = |pin: &AxiPort| {
        name.truncate(bus.len());
        name.push_str(pin.suffix);
        match &dut.header {
            Some(header) => header.pin(&name).and_then(|p| p.direction) == Some(pin.direction),
            None => {
                dut.ports.is_empty()
                    || dut.ports.get(name.as_str()).and_then(|p| p.direction) == Some(pin.direction)
            }
        }
    };
    if !escaped && m_axi_ports().filter(|p| !simulated(p)).all(&mut declared) {
        return None;
    }
    let explicit = |pin: &&AxiPort| {
        if simulated(pin) {
            escaped
        } else {
            declared(pin)
        }
    };
    Some(m_axi_ports().filter(explicit).collect())
}

/// The memory model counts bytes in N and ID bits in R and W.
/// Its local wires take their actual widths from the DUT.
pub(super) fn pin_range(pin: &AxiPort) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| match pin.width_rule() {
        AxiWidth::Data => f.write_str("[8*N-1:0] "),
        AxiWidth::Strobe => f.write_str("[N-1:0] "),
        AxiWidth::Id { write: true } => f.write_str("[W-1:0] "),
        AxiWidth::Id { write: false } => f.write_str("[R-1:0] "),
        AxiWidth::Fixed(_) | AxiWidth::Address => {
            write!(f, "[{}:0] ", pin.width(0, AXI_ADDR_WIDTH, 1) - 1)
        }
    })
}

#[derive(Template)]
#[template(path = "run_cosim.tcl.j2", escape = "none")]
struct TclTemplate<'a> {
    spec: &'a KernelSpec,
    tb_dir: &'a Path,
    tb_sv_file: PathBuf,
    dpi_lib: &'a Path,
    part_num: &'a str,
    options: XsimOptions,
}

/// How the simulation is run, as opposed to what is simulated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XsimOptions {
    /// Log all signals to a waveform database.
    pub save_waveform: bool,
    /// Target a Vivado old enough to predate the `xsim.*` fileset properties.
    pub legacy: bool,
    /// Hand the simulation to the Vivado GUI instead of running it headless.
    pub start_gui: bool,
}

pub fn render_tb(spec: &KernelSpec, ctx: &CosimContext) -> Result<String> {
    super::render(spec, ctx, None, |tb| tb.as_wrapper().render())
}

pub(crate) fn tb_path(spec: &KernelSpec, tb_dir: &Path) -> PathBuf {
    tb_dir.join(format!("tb_{}.sv", spec.top_name))
}

pub fn render_tcl(
    spec: &KernelSpec,
    tb_dir: &Path,
    dpi_lib: &Path,
    part_num: &str,
    options: XsimOptions,
) -> Result<String> {
    TclTemplate {
        spec,
        tb_dir,
        tb_sv_file: tb_path(spec, tb_dir),
        dpi_lib,
        part_num,
        options,
    }
    .render()
    .map_err(|e| CosimError::Metadata(format!("template render failed: {e}")))
}

// xelab passes -sv_root unquoted to the linker as a search directory.
// Keep directories that need quoting in the library path, which it quotes.
fn dpi_root(lib: &Path) -> &Path {
    lib.ancestors()
        .skip(1)
        .find(|dir| {
            dir.to_str()
                .is_some_and(|s| !s.is_empty() && s.chars().all(unquoted))
        })
        .unwrap_or_else(|| Path::new("."))
}

fn unquoted(c: char) -> bool {
    !c.is_ascii() || c.is_ascii_alphanumeric() || "/_.-+:,@%=".contains(c)
}

/// Keep paths together in Tcl words and double quotes. The braced xelab
/// options pass the backslashes through to the generated shell script.
fn tcl_word(path: &Path) -> Result<impl fmt::Display + '_> {
    use fmt::Write as _;
    let path = path.to_str().ok_or_else(|| {
        CosimError::Metadata(format!("XSim Tcl requires UTF-8 paths: {}", path.display()))
    })?;
    Ok(fmt::from_fn(move |f| {
        for c in path.chars() {
            match c {
                '\n' => f.write_str("\\n")?,
                '\r' => f.write_str("\\r")?,
                _ if unquoted(c) => f.write_char(c)?,
                _ => write!(f, "\\{c}")?,
            }
        }
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{mmap, scalar};
    use crate::metadata::Mode;
    use std::os::unix::ffi::OsStrExt as _;

    /// A work directory, and the files under it, may have spaces and other
    /// characters Tcl splits or substitutes on: each stays one word.
    #[test]
    fn tcl_paths_stay_one_word() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![]);
        spec.verilog_files.push("/x/a b/Top.v".into());
        spec.tcl_files.push("/x/a b/[ip]\ninit\r.tcl".into());
        let render = |lib| {
            render_tcl(
                &spec,
                Path::new("/work/my run $1;{x}"),
                lib,
                "xcu55c-fsvh2892-2L-e",
                XsimOptions::default(),
            )
        };
        let tcl = render(Path::new("/tmp/my libs (x)/libfrt_dpi_xsim.so")).expect("render Tcl");
        let bad = std::ffi::OsStr::from_bytes(b"/tmp/\xff/libfrt_dpi_xsim.so");
        let err =
            render(Path::new(bad)).expect_err("a replacement character would change the file");
        assert!(err.to_string().contains("UTF-8"), "{err}");
        for line in [
            r"create_project -force cosim /work/my\ run\ \$1\;\{x\}/run -part",
            r#"set ORIG_RTL_PATH "/work/my\ run\ \$1\;\{x\}""#,
            r"add_files -norecurse -scan_for_includes [list /x/a\ b/Top.v]",
            r"source /x/a\ b/\[ip\]\ninit\r.tcl",
            r"-value {-sv_root /tmp -sv_lib my\ libs\ \(x\)/libfrt_dpi_xsim}",
            r"add_files [list /work/my\ run\ \$1\;\{x\}/tb_Top.sv]",
            r#"set custom_tcl "/work/my\ run\ \$1\;\{x\}/xsim_init.tcl""#,
        ] {
            assert!(tcl.contains(line), "missing `{line}` in:\n{tcl}");
        }
    }

    #[test]
    fn detects_axi_port_widths() {
        let verilog = vec![concat!(
            "module Child #(parameter C_S_AXI_CONTROL_ADDR_WIDTH = 5) ",
            "(output [7:0] m_axi_mem_ARID); endmodule ",
            "module Top #(parameter C_S_AXI_CONTROL_ADDR_WIDTH /* = 5 */ = (6)) ",
            "(output [2 /* :1 */ :0] m_axi_mem_ARID, output m_axi_mem_ARLOCK); endmodule"
        )
        .to_owned()];
        let top = Dut::find(verilog, "Top");
        let dut = Dut::parse(&top);
        assert_eq!(dut.width("m_axi_mem_ARID"), Some(3));
        assert_eq!(dut.width("m_axi_mem_ARLOCK"), Some(1));
        assert_eq!(dut.parameter("C_S_AXI_CONTROL_ADDR_WIDTH"), Some(6));
    }

    /// A 64-bit mmap address occupies two consecutive AXI-Lite words.
    #[test]
    fn splits_mmap_base_address_into_low_and_high_words() {
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![mmap(0, "buf", 32)]);
        spec.args[0].register = crate::metadata::Register::Decoded(0x10);
        let mut ctx = CosimContext::new(&spec).unwrap();
        ctx.buffers.get_mut("buf").unwrap().base_addr = 0xdead_beef_1234_5678;
        let tb = render_tb(&spec, &ctx).expect("render testbench");

        assert!(
            tb.contains("{ 32'h10, 32'h12345678 }"),
            "low word of the base address missing: {tb}"
        );
        assert!(
            tb.contains("{ 32'h14, 32'hdeadbeef }"),
            "high word of the base address missing: {tb}"
        );
    }

    #[test]
    fn control_uses_physical_width_for_large_register_maps() {
        let rtl = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            rtl.path(),
            concat!(
                "module Top #(parameter C_S_AXI_CONTROL_ADDR_WIDTH = 8) ",
                "(input [C_S_AXI_CONTROL_ADDR_WIDTH+6:0] s_axi_control_AWADDR, ",
                "input [31:0] s_axi_control_ARADDR); endmodule"
            ),
        )
        .unwrap();
        let mut spec = KernelSpec::new("Top".into(), Mode::Vitis, vec![scalar(0, "value", 64)]);
        spec.verilog_files.push(rtl.path().to_owned());
        spec.args[0].register = crate::metadata::Register::Decoded(0x100);
        let mut ctx = CosimContext::default();
        ctx.scalars.insert(0, vec![0; 8]);
        let tb = render_tb(&spec, &ctx).expect("render testbench");

        // XSim leaves undriven high input bits at Z.
        for port in ["s_axi_control_AWADDR", "s_axi_control_ARADDR"] {
            assert!(tb.contains(&format!("reg [31:0] {port} = 0;")));
            assert!(tb.contains(&format!(".{port}($bits(dut.{port})'({port}))")));
        }
        for port in ["s_axi_control_WDATA", "s_axi_control_WSTRB"] {
            assert!(tb.contains(&format!("reg [$bits(dut.{port})-1:0] {port} = 0;")));
        }
        assert!(tb.contains("$bits(dut.s_axi_control_AWADDR) < 9"));
        assert!(tb.contains("$fatal(1, \"register offsets require 9 bits"));
        assert!(tb.contains("{ 32'h100"));
        assert!(tb.contains("{ 32'h104"));
    }
}
