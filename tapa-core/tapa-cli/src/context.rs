//! Per-invocation execution context shared by the chained step pipeline.

use std::path::{Path, PathBuf};

use tapa_xilinx::{absolute_path, RemoteConfig};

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
    pub fn with_tool_runner<R>(&self, f: impl FnOnce(&dyn tapa_xilinx::ToolRunner) -> R) -> R {
        if let Some(cfg) = self.remote_config.as_ref() {
            let session = std::sync::Arc::new(tapa_xilinx::SshSession::new(cfg.clone()));
            let runner = tapa_xilinx::RemoteToolRunner::new(session);
            f(&runner)
        } else {
            let runner = tapa_xilinx::LocalToolRunner::new();
            f(&runner)
        }
    }

    pub fn switch_work_dir(&mut self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)?;
        self.work_dir = absolute_path(path);
        Ok(())
    }
}
