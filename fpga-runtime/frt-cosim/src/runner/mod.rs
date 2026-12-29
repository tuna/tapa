pub mod environ;
pub mod verilator;
pub mod xsim;

use crate::{context::CosimContext, error::Result, metadata::KernelSpec};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

/// The simulator process and any private inputs it still reads.
pub struct Simulation(pub Child, pub Option<tempfile::TempDir>);

pub trait SimRunner {
    /// Write a simulation environment without launching the simulator.
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()>;
    /// Build and run with the current arguments. Keep the directory alive
    /// for the lifetime of the child.
    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Simulation>;
}

pub fn configure_sim_command(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
}

// Apply the per-run mapping after the vendor environment, which can
// contain a previous run's DPI configuration.
fn simulator(program: &Path, dir: &Path, ctx: &CosimContext) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .envs(environ::xilinx_environ())
        .env(frt_shm::env::TAPA_DPI_CONFIG, ctx.dpi_config_json());
    configure_sim_command(&mut cmd);
    cmd
}
