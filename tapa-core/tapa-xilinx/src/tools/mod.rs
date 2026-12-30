pub mod aie;
pub mod hls;
pub mod package_xo;
pub mod slash;
pub mod vitis;
pub mod vivado;

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};
use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;
use vitis::timing::KernelTiming;

fn requested_hz(target_mhz: u32) -> u64 {
    u64::from(target_mhz) * 1_000_000
}

/// Packaged `kernel.xml` declarations shared by the Vitis and SLASH linkers.
#[derive(Debug, Deserialize)]
struct KernelDocument<'a> {
    #[serde(borrow)]
    kernel: KernelMetadata<'a>,
}

#[derive(Debug, Deserialize)]
struct KernelMetadata<'a> {
    #[serde(rename = "@name", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "@hwControlProtocol", borrow)]
    hw_control_protocol: Cow<'a, str>,
    #[serde(borrow)]
    ports: PortList<'a>,
    #[serde(borrow)]
    args: ArgList<'a>,
}

#[derive(Debug, Deserialize)]
struct PortList<'a> {
    #[serde(rename = "port", default, borrow)]
    ports: Vec<PhysicalPort<'a>>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct PhysicalPort<'a> {
    #[serde(rename = "@name", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "@mode", borrow)]
    mode: Cow<'a, str>,
    #[serde(rename = "@dataWidth")]
    data_width: u32,
}

#[derive(Debug, Deserialize)]
struct ArgList<'a> {
    #[serde(rename = "arg", default, borrow)]
    args: Vec<KernelArgument<'a>>,
}

#[derive(Debug, Deserialize)]
struct KernelArgument<'a> {
    #[serde(rename = "@name", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "@addressQualifier")]
    address_qualifier: u8,
    #[serde(rename = "@port", borrow)]
    port: Cow<'a, str>,
    // Both linkers require this XML attribute, even though binding uses the port.
    #[serde(rename = "@type", borrow)]
    _ctype: Cow<'a, str>,
}

/// A routed PL kernel measurement and the report it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedTiming {
    pub kernel: KernelTiming,
    pub report: Utf8PathBuf,
}

/// Simulation and AI Engine-only links have no routed PL kernel timing.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkOutput {
    pub bitstream: Utf8PathBuf,
    pub requested_mhz: u32,
    pub recorded_mhz: f64,
    pub timing: Option<RoutedTiming>,
    pub stdout: String,
    pub stderr: String,
}

fn run_checked(runner: &dyn ToolRunner, inv: &ToolInvocation) -> Result<ToolOutput> {
    let output = runner.run(inv)?;
    if output.exit_code != 0 {
        return Err(tool_failure(&inv.program, output));
    }
    Ok(output)
}

/// Map a failed (non-zero-exit) tool run into a
/// [`XilinxError::ToolFailure`], folding the output streams so the
/// diagnostics survive whichever stream the tool logged to.
fn tool_failure(program: &str, out: ToolOutput) -> XilinxError {
    XilinxError::ToolFailure {
        program: program.into(),
        code: out.exit_code,
        stderr: merged_failure_output(out.stdout, out.stderr),
    }
}

fn merged_failure_output(stdout: String, stderr: String) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, _) => stderr,
        (_, true) => stdout,
        (false, false) => format!("stdout:\n{stdout}\nstderr:\n{stderr}"),
    }
}

/// Preserve both the input path and the file it denotes. Cleanup operates
/// on directory entries, so only parent symlinks participate in their keys.
struct LinkFiles {
    paths: BTreeSet<PathBuf>,
    error: fn(String) -> XilinxError,
}

// Preserve the selected directory entry. XO sidecars follow the requested
// package name, and replacing a link output must leave a symlink target intact.
fn artifact_path(path: &Utf8Path) -> std::io::Result<Utf8PathBuf> {
    if path.is_relative() && path.is_symlink() {
        let parent = path.parent().expect("relative symlink");
        return Ok(link_path(parent)?.join(path.file_name().expect("symlink")));
    }
    link_path(path)
}

fn link_path(path: &Utf8Path) -> std::io::Result<Utf8PathBuf> {
    crate::try_utf8(crate::absolute_path(path.as_std_path()))
}

fn entry(path: &Path) -> std::io::Result<PathBuf> {
    Ok(fs_err::canonicalize(path.parent().unwrap_or(path))?
        .join(path.file_name().unwrap_or_default()))
}

impl LinkFiles {
    fn new(error: fn(String) -> XilinxError) -> Self {
        Self {
            paths: BTreeSet::new(),
            error,
        }
    }

    fn input(&mut self, path: &Utf8Path, label: &str) -> Result<Utf8PathBuf> {
        let resolved = link_path(path)?;
        validate_input(&resolved, label, self.error)?;
        self.protect(path.as_std_path())?;
        Ok(resolved)
    }

    fn protect(&mut self, path: &Path) -> Result<()> {
        self.paths.insert(fs_err::canonicalize(path)?);
        self.protect_links(path)
    }

    fn protect_links(&mut self, path: &Path) -> Result<()> {
        // Unlinking any symlink along the way breaks the user's input.
        // Its target can itself traverse other directory or file symlinks.
        let mut pending = vec![std::path::absolute(path)?];
        while let Some(path) = pending.pop() {
            for link in path.ancestors().filter(|p| p.is_symlink()) {
                if self.paths.insert(entry(link)?) {
                    let parent = link.parent().expect("a symlink has a parent");
                    pending.push(parent.join(fs_err::read_link(link)?));
                }
            }
        }
        Ok(())
    }

    fn output(&mut self, path: &Utf8Path) -> Result<()> {
        self.reserve(path.as_std_path(), "link output")
    }

    fn reserve(&mut self, path: &Path, label: &str) -> Result<()> {
        if !self.paths.insert(entry(path)?) {
            return Err((self.error)(format!(
                "{label} `{}` overlaps another input or output",
                path.display()
            )));
        }
        Ok(())
    }

    /// Replacing an extracted IP directory also removes its descendants.
    fn occupied(&self, dir: &Utf8Path, names: &[&str]) -> Result<bool> {
        let root = fs_err::canonicalize(dir)?;
        Ok(names.iter().any(|name| {
            let path = root.join(name);
            self.paths.iter().any(|input| input.starts_with(&path))
        }))
    }

    fn scratch(
        &self,
        dir: &Utf8Path,
        names: &[&str],
    ) -> Result<(Utf8PathBuf, Option<tempfile::TempDir>)> {
        if self.occupied(dir, names)? {
            let staging = tempfile::tempdir_in(dir)?;
            return Ok((crate::util::utf8(staging.path()), Some(staging)));
        }
        Ok((dir.to_owned(), None))
    }
}

/// Invalidate a previous output before running a tool. A missing file is
/// already invalidated. Propagate every other error with its original path.
pub fn remove_stale_output(path: impl AsRef<Path>) -> std::io::Result<()> {
    match fs_err::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Rename a sibling into place so hard links never share a write.
fn stage_file(path: Utf8PathBuf, mut source: impl std::io::Read) -> std::io::Result<Utf8PathBuf> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().expect("staged file has a parent"))?;
    std::io::copy(&mut source, &mut temp)?;
    temp.persist(&path).map_err(|e| e.error)?;
    Ok(path)
}

/// An input path must name an existing file, labeled with what it is.
fn validate_input(
    path: &Utf8Path,
    label: &str,
    variant: impl FnOnce(String) -> XilinxError,
) -> Result<()> {
    if path.is_file() {
        Ok(())
    } else {
        Err(variant(format!("{label} `{path}` is not a file")))
    }
}
