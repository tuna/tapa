use super::{simulator, RunFiles, SimRunner};
use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::xsim::{self, XsimOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use which::which;

pub struct XsimRunner {
    pub dpi_lib: PathBuf,
    pub options: XsimOptions,
    pub part_num_override: Option<String>,
}

impl SimRunner for XsimRunner {
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<RunFiles> {
        let part = self
            .part_num_override
            .as_deref()
            .or(spec.part_num.as_deref())
            .unwrap_or("xc7a100tcsg324-1");
        apply_default_nettype_wire(spec)?;
        std::fs::write(xsim::tb_path(spec, tb_dir), xsim::render_tb(spec, ctx)?)?;
        std::fs::write(
            tb_dir.join("run_cosim.tcl"),
            xsim::render_tcl(spec, tb_dir, &self.dpi_lib, part, self.options)?,
        )?;
        Ok(RunFiles(tb_dir.to_owned(), None))
    }

    fn spawn(
        &self,
        _spec: &KernelSpec,
        ctx: &CosimContext,
        RunFiles(tb_dir, _): &RunFiles,
    ) -> Result<std::process::Child> {
        let mode = if self.options.start_gui {
            "gui"
        } else {
            "batch"
        };
        let home = tb_dir.join("run");
        std::fs::create_dir_all(&home)?;
        let vivado_bin = which("vivado").map_err(|_e| CosimError::ToolNotFound("vivado".into()))?;
        Ok(simulator(&vivado_bin, tb_dir, ctx)
            .args(["-mode", mode, "-source", "run_cosim.tcl"])
            .env("HOME", &home)
            .env("TMPDIR", home)
            .spawn()?)
    }
}

fn apply_default_nettype_wire(spec: &KernelSpec) -> Result<()> {
    const PREFIX: &[u8] = b"`default_nettype";
    for file in &spec.verilog_files {
        if !crate::has_ext(file, &["v", "sv"], false) {
            continue;
        }
        // Read only enough bytes to check for the prefix, avoiding a full
        // read_to_string when the directive is already present.
        {
            let mut f = std::fs::File::open(file)?;
            let mut buf = [0u8; PREFIX.len()];
            if f.read(&mut buf)? == PREFIX.len() && buf == *PREFIX {
                continue;
            }
        }
        let content = std::fs::read_to_string(file)?;
        std::fs::write(file, format!("`default_nettype wire\n{content}"))?;
    }
    Ok(())
}
