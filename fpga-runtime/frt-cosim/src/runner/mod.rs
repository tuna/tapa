pub mod environ;
pub mod verilator;
pub mod xsim;

use crate::{context::CosimContext, error::Result, metadata::KernelSpec};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use tempfile::TempDir;

/// Keep the simulator and its private inputs together until it exits.
pub struct Simulation {
    pub child: Child,
    pub files: TempDir,
}

impl Simulation {
    pub fn spawn(mut cmd: Command, ctx: &CosimContext, files: TempDir) -> Result<Self> {
        #[cfg(unix)]
        cmd.process_group(0);
        // Vendor settings can contain a previous run's DPI configuration.
        let path = ctx.write_dpi_config(files.path())?;
        let child = cmd.env(frt_shm::env::TAPA_DPI_CONFIG, path).spawn()?;
        Ok(Self { child, files })
    }
}

pub trait SimRunner {
    /// Write a simulation environment without launching the simulator.
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()>;
    /// Build and run with the current arguments. Keep the directory alive
    /// for the lifetime of the child.
    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Simulation>;
}

fn simulator(program: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir).envs(environ::xilinx_environ());
    cmd
}
