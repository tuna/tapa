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
        let wrapper = xsim::tb_file(spec);
        let outputs = [wrapper.as_str(), "run_cosim.tcl", "xsim_init.tcl"];
        let work = super::staging(spec, &self.dpi_lib, tb_dir, &outputs)?;
        super::subdir(tb_dir, "run")?;
        let (code, script) = self.render(spec, ctx, tb_dir)?;
        std::fs::write(work.path().join(wrapper), code)?;
        std::fs::write(work.path().join("run_cosim.tcl"), script)?;
        let sources = spec
            .verilog_files
            .iter()
            .filter(|file| crate::has_ext(file, &["v", "sv"]));
        for file in sources.clone() {
            super::source_info(file)?;
        }
        for file in sources {
            reset_nettype(file)?;
        }
        super::publish(work.path(), tb_dir)
    }

    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Simulation> {
        self.prepare(spec, ctx, tb_dir)?;
        let mode = if self.options.start_gui {
            "gui"
        } else {
            "batch"
        };
        let home = tb_dir.join("run");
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
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().join("Top.v");
    let rtl = b"// caf\xe9\nmodule Top(); endmodule\n";
    std::fs::write(&top, rtl).unwrap();
    let wrapper = dir.path().join("tb_Top.sv");
    let child = dir.path().join("helper.vh");
    let helper = b"module tb_Top(); endmodule\n";
    std::fs::write(&wrapper, helper).unwrap();
    std::os::unix::fs::symlink(&wrapper, &child).unwrap();
    let mut spec = KernelSpec::new("Top".into(), crate::metadata::Mode::Hls, vec![]);
    spec.verilog_files = vec![top.clone(), child.clone()];
    let runner = XsimRunner {
        dpi_lib: "lib.so".into(),
        options: XsimOptions::default(),
        part_num_override: None,
    };
    let prepare = || runner.prepare(&spec, &CosimContext::default(), dir.path());
    let error = prepare().unwrap_err();
    assert!(error.to_string().contains("helper.vh"), "{error}");
    assert_eq!(std::fs::read(&top).unwrap(), rtl);
    assert_eq!(std::fs::read(&wrapper).unwrap(), helper);

    // A stale output link in the other direction is safe to replace.
    std::fs::remove_file(&child).unwrap();
    std::fs::rename(&wrapper, &child).unwrap();
    std::os::unix::fs::symlink(&child, &wrapper).unwrap();
    let project = dir.path().join("run");
    std::os::unix::fs::symlink(dir.path(), &project).unwrap();
    assert!(prepare().is_err());
    assert_eq!(std::fs::read(&top).unwrap(), rtl);
    std::fs::remove_file(project).unwrap();
    prepare().unwrap();
    prepare().unwrap();
    assert_eq!(std::fs::read(&child).unwrap(), helper);
    let bytes = std::fs::read(&top).unwrap();
    assert_eq!(
        bytes.strip_prefix(b"`default_nettype wire\n"),
        Some(rtl.as_slice())
    );
}
