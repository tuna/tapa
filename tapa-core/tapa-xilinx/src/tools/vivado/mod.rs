//! Vivado TCL runner for `vivado -mode batch -source <tcl>`.

use camino::Utf8PathBuf;

use crate::error::Result;
use crate::runtime::process::{ToolInvocation, ToolRunner};
use crate::ToolValue;

#[derive(Debug, Clone)]
pub struct VivadoJob {
    pub tcl: String,
    pub uploads: Vec<Utf8PathBuf>,
    pub downloads: Vec<Utf8PathBuf>,
    pub work_dir: Option<Utf8PathBuf>,
    /// Arguments forwarded to the TCL script after `-tclargs`.
    pub tclargs: Vec<ToolValue>,
}

impl VivadoJob {
    pub fn new(tcl: impl Into<String>) -> Self {
        Self {
            tcl: tcl.into(),
            uploads: Vec::new(),
            downloads: Vec::new(),
            work_dir: None,
            tclargs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VivadoOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Invoke Vivado via the provided runner. Writes the TCL script into a
/// tempfile on the local side and points `vivado -source` at it.
///
/// When `job.work_dir` is unset, the runner allocates a per-call
/// temporary directory and uses it as both `cwd` and `HOME`. Vivado
/// otherwise writes `~/.Xilinx` state
/// into the caller's home dir, which breaks under sandboxed or
/// unwritable homes (e.g. Bazel exec) and races between parallel
/// runs.
pub fn run_vivado(runner: &dyn ToolRunner, job: &VivadoJob) -> Result<VivadoOutput> {
    let tmp = tempfile::NamedTempFile::new()?;
    std::fs::write(tmp.path(), job.tcl.as_bytes())?;
    let tmp_path = crate::util::utf8(tmp.path());
    let scratch;
    let work_dir = if let Some(dir) = &job.work_dir {
        dir.clone()
    } else {
        scratch = tempfile::tempdir()?;
        crate::util::utf8(scratch.path())
    };
    let mut inv = ToolInvocation::new("vivado")
        .arg("-mode")
        .arg("batch")
        .arg("-source")
        .arg(ToolValue::path(&tmp_path))
        .arg("-nojournal")
        .arg("-nolog")
        .with_cwd_and_home(work_dir);
    if !job.tclargs.is_empty() {
        inv = inv.arg("-tclargs");
        inv.args.extend_from_slice(&job.tclargs);
    }
    inv.uploads.clone_from(&job.uploads);
    inv.uploads.push(tmp_path);
    inv.downloads.clone_from(&job.downloads);
    let out = super::run_checked(runner, &inv)?;
    Ok(VivadoOutput {
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::process::{MockToolRunner, ToolOutput};

    #[test]
    fn run_vivado_builds_expected_invocation() {
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        let job = VivadoJob::new("puts hi\nexit");
        run_vivado(&runner, &job).unwrap();
        let call = &runner.calls()[0];
        assert_eq!(call.program, "vivado");
        assert!(call.local_args().contains(&"-mode".to_string()));
        assert!(call.local_args().contains(&"batch".to_string()));
        assert!(call.local_args().contains(&"-source".to_string()));
    }

    #[test]
    fn run_vivado_surfaces_tool_failure() {
        let runner = MockToolRunner::new();
        runner.push_ok(
            "vivado",
            ToolOutput {
                exit_code: 1,
                stdout: "TCL command context".into(),
                stderr: "bad TCL".into(),
            },
        );
        let err = run_vivado(&runner, &VivadoJob::new("exit 1")).unwrap_err();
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
