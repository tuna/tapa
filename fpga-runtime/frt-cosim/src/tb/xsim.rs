use askama::Template;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tapa_protocol::{AxiPort, AxiWidth, PortDir, AXI_ADDR_WIDTH, S_AXI_NAME};

use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::{Arguments, Backend, Dut, MmapArg, MmapBus};

impl Dut {
    pub(super) fn control_width(&self, args: &Arguments) -> Result<u32> {
        // Include the fixed control and interrupt registers through 0x0c.
        let required_control_width = args
            .mmaps
            .iter()
            .map(|a| a.registers.end())
            .chain(args.scalars.iter().map(|a| a.registers.end()))
            .copied()
            .fold(0x0c, u32::max)
            .bit_width();
        match self.control_width {
            Some(declared) if declared < required_control_width => {
                Err(CosimError::Metadata(format!(
                    "packaged control address port is {declared} bits, but register offsets require {required_control_width} bits"
                )))
            }
            Some(declared) => Ok(declared),
            None => Ok(required_control_width.max(8)),
        }
    }

    pub(super) fn axi_width(&self, arg: &MmapArg, suffix: &str) -> usize {
        self.width(&format!("{}{suffix}", arg.axi)).unwrap_or(1)
    }
}

/// The testbench drives the AXI-Lite master. It shares the catalog's
/// direction and width rules with the memory master, with 32-bit data.
pub(super) fn control_declaration(signal: &str, address: u32) -> String {
    let port = tapa_protocol::m_axi_ports()
        .find(|port| port.suffix.strip_prefix('_') == Some(signal))
        .expect("AXI-Lite is a subset of AXI");
    let range = match port.width(32, address, 1) {
        1 => String::new(),
        width => format!("[{}:0] ", width - 1),
    };
    let (kind, init) = match port.direction {
        PortDir::Output => ("reg", " = 0"),
        PortDir::Input => ("wire", ""),
    };
    format!("{kind} {range}{S_AXI_NAME}_{signal}{init};")
}

impl MmapArg<'_> {
    pub(super) fn declaration(
        &self,
        port: &AxiPort,
        &(id_width, lock_width): &(usize, usize),
    ) -> String {
        // Keep a packed range for parameterized pins even at one bit.
        // AXI3 modules declare two-bit LOCK signals instead of AXI4's one.
        let width = match port.width_rule() {
            AxiWidth::Fixed(1) if port.suffix.ends_with("LOCK") => Some(lock_width),
            AxiWidth::Fixed(1) => None,
            AxiWidth::Fixed(n) => Some(n as usize),
            AxiWidth::Address => Some(AXI_ADDR_WIDTH as usize),
            AxiWidth::Data => Some(self.data_width_bytes() * 8),
            AxiWidth::Strobe => Some(self.data_width_bytes()),
            AxiWidth::Id => Some(id_width),
        };
        let range = width.map_or_else(String::new, |bits| format!("[{}:0] ", bits - 1));
        let (kind, init) = match (port.direction, port.suffix) {
            (PortDir::Output, _) => ("wire", ""),
            (PortDir::Input, "_AWREADY" | "_WREADY") => ("reg ", " = 1"),
            (PortDir::Input, "_ARREADY") => ("reg ", " = 0"),
            (PortDir::Input, _) => ("reg", " = 0"),
        };
        format!("{kind} {range}m_axi_{}{}{init};", self.ident, port.suffix)
    }
}

impl MmapBus<'_> {
    pub(super) fn sv_memory(&self) -> String {
        if self.regions.len() == 1 {
            return format!("\"{}\"", self.port.name);
        }
        self.select(
            |base| format!("64'h{base:016x}"),
            |arg| format!("string'(\"{}\")", arg.name),
        )
    }
}

#[derive(Template)]
#[template(path = "run_cosim.tcl.j2", escape = "none")]
struct TclTemplate {
    tb_dir: String,
    part_num: String,
    verilog_files: Vec<String>,
    tcl_files: Vec<String>,
    xci_files: Vec<String>,
    tb_sv_file: String,
    tb_top: String,
    dpi_sv_root: String,
    dpi_sv_lib: String,
    save_waveform: bool,
    legacy: bool,
    start_gui: bool,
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

pub struct XsimTbGenerator<'a> {
    spec: &'a KernelSpec,
    dpi_lib: &'a Path,
    base_addresses: &'a HashMap<String, u64>,
    scalar_values: &'a HashMap<u32, Vec<u8>>,
    part_num: &'a str,
    options: XsimOptions,
}

impl<'a> XsimTbGenerator<'a> {
    pub fn new(
        spec: &'a KernelSpec,
        dpi_lib: &'a Path,
        base_addresses: &'a HashMap<String, u64>,
        scalar_values: &'a HashMap<u32, Vec<u8>>,
        part_num: &'a str,
        options: XsimOptions,
    ) -> Self {
        Self {
            spec,
            dpi_lib,
            base_addresses,
            scalar_values,
            part_num,
            options,
        }
    }

    pub fn render_tb(&self) -> Result<String> {
        Backend::Xsim.render(self.spec, self.base_addresses, self.scalar_values)
    }

    pub fn render_tcl(&self, tb_dir: &Path) -> Result<String> {
        let template = TclTemplate {
            tb_dir: tcl_word(tb_dir),
            part_num: self.part_num.to_owned(),
            verilog_files: tcl_words(&self.spec.verilog_files),
            tcl_files: tcl_words(&self.spec.tcl_files),
            xci_files: tcl_words(&self.spec.xci_files),
            tb_sv_file: tcl_word(&tb_dir.join(format!("tb_{}.sv", self.spec.top_name))),
            tb_top: format!("tb_{}", self.spec.top_name),
            dpi_sv_root: self
                .dpi_lib
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_string_lossy()
                .to_string(),
            dpi_sv_lib: self
                .dpi_lib
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            save_waveform: self.options.save_waveform,
            legacy: self.options.legacy,
            start_gui: self.options.start_gui,
        };
        template
            .render()
            .map_err(|e| CosimError::Metadata(format!("template render failed: {e}")))
    }
}

/// `path` as one Tcl word, whatever it holds: a work directory may have
/// spaces or other characters Tcl would split or substitute on. The
/// escapes also hold inside the template's double quotes.
fn tcl_word(path: &Path) -> String {
    let mut word = String::new();
    for c in path.to_string_lossy().chars() {
        if matches!(
            c,
            ' ' | '\t' | '"' | '$' | '[' | ']' | '{' | '}' | '\\' | ';'
        ) {
            word.push('\\');
        }
        word.push(c);
    }
    word
}

fn tcl_words(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|path| tcl_word(path)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{ArgKind, ArgSpec, Mode};

    /// A work directory, and the files under it, may have spaces and other
    /// characters Tcl splits or substitutes on: each stays one word.
    #[test]
    fn tcl_paths_stay_one_word() {
        let spec = KernelSpec {
            top_name: "Top".to_owned(),
            mode: Mode::Vitis,
            args: Vec::new(),
            part_num: None,
            verilog_files: vec![PathBuf::from("/x/a b/Top.v")],
            tcl_files: vec![PathBuf::from("/x/a b/[ip].tcl")],
            xci_files: Vec::new(),
            scalar_register_map: HashMap::new(),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        };
        let tcl = XsimTbGenerator::new(
            &spec,
            Path::new("/tmp/libfrt_dpi_xsim.so"),
            &HashMap::new(),
            &HashMap::new(),
            "xcu55c-fsvh2892-2L-e",
            XsimOptions::default(),
        )
        .render_tcl(Path::new("/work/my run $1;{x}"))
        .expect("render Tcl");
        for line in [
            r"create_project -force cosim /work/my\ run\ \$1\;\{x\}/run -part",
            r#"set ORIG_RTL_PATH "/work/my\ run\ \$1\;\{x\}""#,
            r"add_files -norecurse -scan_for_includes [list /x/a\ b/Top.v]",
            r"source /x/a\ b/\[ip\].tcl",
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
            "module Top #(parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6) ",
            "(output [2:0] m_axi_mem_ARID, output m_axi_mem_ARLOCK); endmodule"
        )
        .to_owned()];
        let dut = Dut::find(verilog, "Top", Dut::parse);
        assert_eq!(dut.width("m_axi_mem_ARID"), Some(3));
        assert_eq!(dut.width("m_axi_mem_ARLOCK"), Some(1));
        assert_eq!(dut.control_width, Some(6));
    }

    /// The testbench programs a 64-bit mmap base address as two 32-bit
    /// control writes, so the template has to split it with a mask and a
    /// shift. Askama spells bitwise AND `bitand`; getting that expression
    /// wrong still renders, and the damage only shows up as a DUT reading
    /// the wrong address under xsim.
    #[test]
    fn splits_mmap_base_address_into_low_and_high_words() {
        let spec = KernelSpec {
            top_name: "Top".to_owned(),
            mode: Mode::Vitis,
            args: vec![ArgSpec::new(
                0,
                "buf".to_owned(),
                ArgKind::Mmap {
                    data_width: 32,
                    addr_width: 64,
                },
            )],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: HashMap::from([("buf".to_owned(), 0x10)]),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        };
        let base_addresses = HashMap::from([("buf".to_owned(), 0xdead_beef_1234_5678_u64)]);
        let tb = XsimTbGenerator::new(
            &spec,
            Path::new("/tmp/libfrt_dpi_xsim.so"),
            &base_addresses,
            &HashMap::new(),
            "xcu55c-fsvh2892-2L-e",
            XsimOptions::default(),
        )
        .render_tb()
        .expect("render testbench");

        assert!(
            tb.contains("32'h12345678"),
            "low word of the base address missing: {tb}"
        );
        assert!(
            tb.contains("32'hdeadbeef"),
            "high word of the base address missing: {tb}"
        );
    }

    #[test]
    fn widens_control_address_bus_for_large_register_map() {
        let spec = KernelSpec {
            top_name: "Top".to_owned(),
            mode: Mode::Vitis,
            args: vec![ArgSpec::new(
                0,
                "value".to_owned(),
                ArgKind::Scalar { width: 64 },
            )],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: HashMap::from([("value".to_owned(), 0x100)]),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        };
        let base_addresses = HashMap::new();
        let scalar_values = HashMap::from([(0, vec![0; 8])]);
        let tb = XsimTbGenerator::new(
            &spec,
            Path::new("/tmp/libfrt_dpi_xsim.so"),
            &base_addresses,
            &scalar_values,
            "xcu55c-fsvh2892-2L-e",
            XsimOptions::default(),
        )
        .render_tb()
        .expect("render testbench");

        assert!(tb.contains("reg [8:0] s_axi_control_AWADDR"));
        assert!(tb.contains("ctrl_write(9'h100"));
        assert!(tb.contains("ctrl_write(9'h104"));
    }
}
