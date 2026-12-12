pub mod aie;
pub mod hls;
pub mod package_xo;
pub mod slash;
pub mod vitis;
pub mod vivado;

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};
use camino::{Utf8Path, Utf8PathBuf};
use vitis::timing::KernelTiming;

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
