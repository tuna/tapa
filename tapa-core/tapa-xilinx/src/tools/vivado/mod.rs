//! Vivado Tcl runner for `vivado -mode batch -source <tcl>`.

use crate::error::Result;
use crate::runtime::process::{ToolInvocation, ToolOutput, ToolRunner};
use crate::ToolValue;

/// Run a batch script with the invocation's arguments forwarded after
/// `-tclargs`. Stage the script alongside the caller's other inputs.
///
/// Use the working directory as HOME to isolate Vivado's `~/.Xilinx`
/// state across workers and from sandboxed or unwritable user homes.
/// A call without a working directory gets its own temporary one.
pub fn run_vivado(
    runner: &dyn ToolRunner,
    tcl: &str,
    mut inv: ToolInvocation,
) -> Result<ToolOutput> {
    let script = tempfile::NamedTempFile::new()?;
    std::fs::write(script.path(), tcl)?;
    let scratch;
    let work_dir = if let Some(dir) = inv.cwd.take() {
        dir
    } else {
        scratch = tempfile::tempdir()?;
        crate::util::utf8(scratch.path())
    };
    let args = std::mem::take(&mut inv.args);
    inv = inv
        .option("-mode", "batch")
        .arg("-source")
        .input_arg(ToolValue::path(crate::util::utf8(script.path())))
        .arg("-nojournal")
        .arg("-nolog")
        .with_cwd_and_home(work_dir);
    if !args.is_empty() {
        inv = inv.arg("-tclargs");
        inv.args.extend(args);
    }
    super::run_checked(runner, &inv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::process::MockToolRunner;

    #[test]
    fn run_vivado_builds_expected_invocation() {
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        run_vivado(&runner, "puts hi\nexit", ToolInvocation::new("vivado")).unwrap();
        let call = &runner.calls()[0];
        assert_eq!(call.program, "vivado");
        let script = &call.uploads[0];
        assert_eq!(
            call.local_args(),
            [
                "-mode",
                "batch",
                "-source",
                script.as_str(),
                "-nojournal",
                "-nolog"
            ]
        );
        let cwd = call.cwd.as_ref().unwrap();
        assert_eq!(call.env["HOME"], ToolValue::path(cwd));
        assert!(!cwd.exists() && !script.exists());
    }

    #[test]
    fn run_vivado_surfaces_tool_failure() {
        let runner = MockToolRunner::new();
        runner.push_exit("vivado", 1, "TCL command context", "bad TCL");
        let err = run_vivado(&runner, "exit 1", ToolInvocation::new("vivado")).unwrap_err();
        let crate::error::XilinxError::ToolFailure {
            code,
            stderr: output,
            ..
        } = err
        else {
            panic!("expected tool failure");
        };
        assert_eq!(code, 1);
        assert!(output.contains("stdout:\nTCL command context"));
        assert!(output.contains("stderr:\nbad TCL"));
    }
}
