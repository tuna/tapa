use super::{simulator, SimRunner, Simulation};
use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::xsim::{self, XsimOptions};
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use which::which;

pub struct XsimRunner {
    pub dpi_lib: PathBuf,
    pub options: XsimOptions,
    pub part_num_override: Option<String>,
}

impl SimRunner for XsimRunner {
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()> {
        let part = self
            .part_num_override
            .as_deref()
            .or(spec.part_num.as_deref())
            .unwrap_or("xc7a100tcsg324-1");
        for file in &spec.verilog_files {
            if crate::has_ext(file, &["v", "sv"], false) {
                reset_nettype(file)?;
            }
        }
        std::fs::write(xsim::tb_path(spec, tb_dir), xsim::render_tb(spec, ctx)?)?;
        std::fs::write(
            tb_dir.join("run_cosim.tcl"),
            xsim::render_tcl(spec, tb_dir, &self.dpi_lib, part, self.options)?,
        )?;
        Ok(())
    }

    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Simulation> {
        self.prepare(spec, ctx, tb_dir)?;
        let mode = if self.options.start_gui {
            "gui"
        } else {
            "batch"
        };
        let home = tb_dir.join("run");
        std::fs::create_dir_all(&home)?;
        let vivado_bin = which("vivado").map_err(|_e| CosimError::ToolNotFound("vivado".into()))?;
        let mut cmd = simulator(&vivado_bin, tb_dir);
        cmd.args(["-mode", mode, "-source", "run_cosim.tcl"])
            .env("HOME", &home)
            .env("TMPDIR", home);
        Simulation::spawn(cmd, ctx, tempfile::tempdir_in(tb_dir)?)
    }
}

// xvlog carries default_nettype across files in a group. Keep the
// original bytes, including comments outside UTF-8.
fn reset_nettype(file: &Path) -> Result<()> {
    let mut source = BufReader::new(std::fs::File::open(file)?);
    if !source.fill_buf()?.starts_with(b"`default_nettype") {
        let mut bytes = b"`default_nettype wire\n".to_vec();
        source.read_to_end(&mut bytes)?;
        std::fs::write(file, bytes)?;
    }
    Ok(())
}

#[test]
fn setup_preserves_source_bytes_and_resets_implicit_nets_once() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let rtl = b"// caf\xe9\nmodule extra; endmodule\n";
    std::fs::write(file.path(), rtl).unwrap();
    reset_nettype(file.path()).unwrap();
    reset_nettype(file.path()).unwrap();
    let bytes = std::fs::read(file.path()).unwrap();
    assert_eq!(
        bytes.strip_prefix(b"`default_nettype wire\n"),
        Some(rtl.as_slice())
    );
}
