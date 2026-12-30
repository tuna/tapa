pub mod environ;
pub mod verilator;
pub mod xsim;

use crate::error::CosimError;
use crate::{context::CosimContext, error::Result, metadata::KernelSpec};
use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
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

/// Check every input before resetting net types or publishing any files.
fn staging(spec: &KernelSpec, dpi: &Path, dir: &Path, names: &[&str]) -> Result<TempDir> {
    std::fs::create_dir_all(dir)?;
    let root = dir.canonicalize()?;
    let paths = [&spec.verilog_files, &spec.tcl_files, &spec.xci_files];
    let inputs = paths.into_iter().flatten().map(PathBuf::as_path);
    let mut entries = BTreeSet::new();
    let outputs: Vec<_> = names.iter().map(|name| root.join(name)).collect();
    for path in &outputs {
        if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(CosimError::Metadata(format!(
                "testbench output {} is a directory",
                path.display()
            )));
        }
    }
    let reserved =
        |p: &Path| names.iter().any(|n| p.ends_with(n)) && p.parent().is_some_and(Path::is_dir);
    for file in inputs.chain([dpi]).filter(|p| !p.as_os_str().is_empty()) {
        tapa_protocol::protect_links(file, &mut entries, reserved)?;
        if outputs.iter().any(|out| entries.contains(out)) {
            return Err(CosimError::Metadata(format!(
                "testbench output overlaps simulation input {}",
                file.display()
            )));
        }
    }
    Ok(tempfile::tempdir_in(root)?)
}

fn source_info(source: &Path) -> Result<std::fs::Metadata> {
    let info = std::fs::metadata(source)?;
    if !info.is_file() {
        return Err(CosimError::Metadata(format!(
            "expected a regular file at {}",
            source.display()
        )));
    }
    Ok(info)
}

// The caller chooses the work directory, which can itself be a link.
// Only descend through real output directories beneath that root.
fn subdir(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf> {
    let dir = root.join(relative);
    if dir.is_symlink() {
        return Err(CosimError::Metadata(format!(
            "simulation output directory {} is a symbolic link",
            dir.display()
        )));
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

// Use a stream instead of copy_file_range, which can expose zeroed RTL
// on ZFS. A private copy also isolates inputs from IP replacement.
fn copy_file(source: &Path, dir: &Path) -> Result<()> {
    let Some(name) = source.file_name() else {
        return Ok(());
    };
    let info = source_info(source)?;
    let mut input = std::fs::File::open(source)?;
    let mut copy = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut input as &mut dyn std::io::Read, &mut copy)?;
    copy.as_file().set_permissions(info.permissions())?;
    copy.persist(dir.join(name)).map_err(std::io::Error::from)?;
    Ok(())
}

// Replace inspection and build files without writing through old links.
fn publish(staging: &Path, dir: &Path) -> Result<()> {
    let mut pending = vec![(staging.to_owned(), dir.to_owned())];
    while let Some((source, output)) = pending.pop() {
        let links = tempfile::tempdir_in(&output)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            let file = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push((file, subdir(&output, name)?));
                continue;
            }
            let link = links.path().join(&name);
            if std::fs::hard_link(&file, &link).is_ok() {
                std::fs::rename(link, output.join(name))?;
            } else {
                copy_file(&file, &output)?;
            }
        }
    }
    Ok(())
}
