//! `tapacc` semantic-analyzer invocation for `tapa analyze`.
//!
//! Drives the `tapacc` binary against the original source files and hands
//! back its raw JSON stdout. Parsing is the caller's job: `analyze` persists
//! these bytes verbatim as a debug artifact *before* interpreting them, so a
//! `tapacc` output that fails to parse is still on disk to look at.

use std::fs;
use std::path::Path;
use std::process::Command;

use super::{AnalyzeArgs, AnalyzeTarget};
use crate::error::{CliError, Result};
use crate::tapacc::cflags::{get_system_cflags, get_tapacc_cflags};
use crate::tapacc::discover::find_tapacc;
use crate::tapacc::{TAPACC_HLS_SHIM, TAPACC_HLS_SHIM_FILE};

/// Run `tapacc` and return its requested flow and verbatim JSON stdout.
///
/// The analysis shim ([`TAPACC_HLS_SHIM`]) is written into `work_dir` and
/// force-included here so tapacc's clang can type-check Vitis HLS headers it
/// otherwise rejects. It is deliberately *not* part of the shared cflags:
/// tapacc mirrors the user's sources verbatim, so the stub macros must never
/// become part of the flags the mirrored tree or the HLS jobs compile with.
pub(super) fn run_tapacc(args: &AnalyzeArgs, work_dir: &Path) -> Result<(AnalyzeTarget, String)> {
    let tapacc = args.tapacc.clone().map_or_else(find_tapacc, Ok)?;
    let analysis_flags = get_tapacc_cflags().into_iter().chain(get_system_cflags());
    fs::create_dir_all(work_dir)?;
    let flow = args.flow()?;
    let shim = work_dir.join(TAPACC_HLS_SHIM_FILE);
    fs::write(&shim, TAPACC_HLS_SHIM)?;

    // The rewritten-source tree: tapacc mirrors the user's sources here
    // and every task's `srcs` manifest names files relative to its root.
    let emit_dir = work_dir.join(crate::tapacc::REWRITTEN_DIR);
    fs::create_dir_all(&emit_dir)?;

    let mut cmd = Command::new(&tapacc);
    cmd.args(&args.input_files)
        .args(["-top", &args.top, "--target", flow.as_str()])
        .args(args.task_target_args())
        .arg("-emit-dir")
        .arg(emit_dir)
        .arg("--")
        .args(args.user_cflags())
        .args(analysis_flags)
        .arg("-include")
        .arg(shim)
        .args(["-DTAPA_TARGET_DEVICE_", "-DTAPA_TARGET_STUB_"]);

    // tapacc rewrites sources in place. A failed or interrupted analysis
    // would otherwise leave the previous graph paired with those sources.
    match fs_err::remove_file(crate::state::work::path_in(work_dir)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let output = cmd.output().map_err(|e| CliError::TapaccNotExecutable {
        path: tapacc,
        reason: e.to_string(),
    })?;
    if !output.status.success() {
        return Err(CliError::TapaccFailed {
            code: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    // Non-fatal tapacc diagnostics (warnings, and the vendor-usage remarks
    // that suggest portable alternatives) reach the user; stdout stays the
    // machine-read JSON only.
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    String::from_utf8(output.stdout)
        .map(|stdout| (flow, stdout))
        .map_err(|e| CliError::Codegen(format!("`tapacc` emitted non-UTF-8 output: {e}")))
}
