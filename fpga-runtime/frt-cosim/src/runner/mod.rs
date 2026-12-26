pub mod environ;
pub mod verilator;
pub mod xsim;

use crate::{context::CosimContext, error::Result, metadata::KernelSpec};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

pub trait SimRunner {
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()>;
    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Child>;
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
