//! Per-invocation execution context shared by the chained step pipeline.

use std::path::{Path, PathBuf};

use tapa_xilinx::{absolute_path, LocalToolRunner, RemoteConfig, SshSession, ToolRunner};

use crate::globals::GlobalArgs;

#[derive(Debug)]
pub struct CliContext {
    /// Store an absolute path so a remote tool can relocate even a
    /// work directory that the first step has yet to create.
    pub work_dir: PathBuf,
    /// Resolved remote config (`~/.taparc` + CLI overrides). `None`
    /// means the run is purely local.
    pub remote_config: Option<RemoteConfig>,
}

impl CliContext {
    pub fn from_globals(globals: &GlobalArgs) -> Self {
        Self {
            work_dir: absolute_path(&globals.work_dir),
            remote_config: None,
        }
    }

    /// Dispatch `f` with the remote tool runner when a remote config
    /// is active (`~/.taparc` / `--remote-host`), otherwise the local
    /// runner.
    pub fn with_tool_runner<R>(&self, f: impl FnOnce(&dyn ToolRunner) -> R) -> R {
        match &self.remote_config {
            Some(cfg) => f(&SshSession::new(cfg.clone())),
            None => f(&LocalToolRunner),
        }
    }

    pub fn switch_work_dir(&mut self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)?;
        self.work_dir = absolute_path(path);
        Ok(())
    }
}
