use askama::Template;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tapa_protocol::{AxiPort, AxiWidth, PortDir, AXI_ADDR_WIDTH};

use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::names::{escape_verilog_identifier, verilator_identifier};
use crate::tb::{
    classify_args, control_addr_width, mmap_buses, Dut, MmapArg, MmapBus, Naming, ScalarArg,
    StreamArg,
};

/// xsim drives the DUT through escaped Verilog port references, while the
/// testbench state it declares around them must stay bare identifiers.
const NAMING: Naming = Naming {
    ident: verilator_identifier,
    port: escape_verilog_identifier,
};

impl Dut {
    fn axi_width(&self, arg: &MmapArg, suffix: &str) -> usize {
        self.width(&format!("{}{suffix}", arg.axi)).unwrap_or(1)
    }
}

impl MmapArg {
    fn declaration(&self, port: &AxiPort, &(id_width, lock_width): &(usize, usize)) -> String {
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
    fn sv_memory(&self) -> String {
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
#[template(path = "tb_xsim.sv.j2", escape = "none")]
struct SvTemplate<'a> {
    top_name: &'a str,
    mode: &'a str,
    control_addr_width: u32,
    dut: Dut,
    mmap_args: &'a [MmapArg],
    buses: Vec<MmapBus<'a>>,
    scalar_args: Vec<ScalarArg>,
    stream_args: Vec<StreamArg>,
    stream_out_args: Vec<StreamArg>,
    /// The host reads and writes registers during the run (rings).
    control: bool,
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
        let dut = Dut::read(self.spec);
        let (mmap_args, scalar_args, stream_args, stream_out_args) = classify_args(
            self.spec,
            self.scalar_values,
            &dut,
            self.base_addresses,
            NAMING,
            sv_literal,
        )?;
        let mode = self.spec.mode.as_str();
        let required_control_width = control_addr_width(&mmap_args, &scalar_args);
        let control_addr_width = match dut.control_width {
            Some(declared) if declared < required_control_width => {
                return Err(CosimError::Metadata(format!(
                    "packaged control address port is {declared} bits, but register offsets require {required_control_width} bits"
                )));
            }
            Some(declared) => declared,
            None => required_control_width.max(8),
        };
        let template = SvTemplate {
            top_name: &self.spec.top_name,
            mode,
            control_addr_width,
            dut,
            mmap_args: &mmap_args,
            buses: mmap_buses(&mmap_args)?,
            scalar_args,
            stream_args,
            stream_out_args,
            control: !self.spec.rings.is_empty(),
        };
        template
            .render()
            .map_err(|e| CosimError::Metadata(format!("template render failed: {e}")))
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

fn sv_literal(width_bits: u32, bytes_le: &[u8]) -> String {
    use std::fmt::Write;
    let width = width_bits.max(1);
    let hex = bytes_le.iter().rev().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    });
    format!("{width}'h{hex}")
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
        let dut = Dut::find(verilog, "Top");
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
