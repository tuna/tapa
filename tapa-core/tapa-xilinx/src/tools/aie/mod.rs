//! AI Engine orchestration: render the ADF graph of an AI Engine partition
//! and compile it with `aiecompiler`. The runtime runs a graph built for a
//! simulator (`frt`'s AI Engine simulation backend).

pub mod graph;
pub mod link;
pub mod pl_control;
pub mod report;

use camino::Utf8PathBuf;
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolRunner};
use crate::tools::run_checked;
use crate::ToolValue;

/// What `aiecompiler` builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AieTarget {
    /// A functional model for `x86simulator`; needs no licence.
    X86sim,
    /// The array configuration (`libadf.a`), also run by `aiesimulator`.
    Hw,
}

impl AieTarget {
    const fn as_str(self) -> &'static str {
        match self {
            Self::X86sim => "x86sim",
            Self::Hw => "hw",
        }
    }
}

/// The device an AI Engine graph is compiled for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AieDevice {
    /// A Vitis platform's `.xpfm`. Remote compilers need the files it references
    /// in the platform directory.
    Platform(Utf8PathBuf),
    /// A part number, for releases whose `aiecompiler` takes `--part`.
    Part(String),
}

/// One `aiecompiler` run over a graph directory holding `graph.cpp`.
#[derive(Debug, Clone, TypedBuilder)]
pub struct AieCompileJob {
    /// The graph directory; the compiler runs there and writes `Work/` and
    /// `libadf.a`.
    pub graph_dir: Utf8PathBuf,
    pub target: AieTarget,
    pub device: AieDevice,
    /// Kernel include directories.
    #[builder(default)]
    pub include_dirs: Vec<Utf8PathBuf>,
    /// Ordered preprocessor definitions (`NAME` or `NAME=VALUE`) and undefinitions (`-UNAME`).
    #[builder(default)]
    pub defines: Vec<String>,
    /// The PL clock in MHz, which every PLIO runs at.
    #[builder(default)]
    pub pl_freq_mhz: Option<f64>,
    /// PL control writes RTP storage directly, without AIE lock operations.
    #[builder(default)]
    pub pl_control: bool,
}

/// Compile and check the kernel mapping. Return the staged archive for the
/// caller to publish once the graph's PLIOs have passed validation too.
pub fn synthesize(
    runner: &dyn ToolRunner,
    job: &AieCompileJob,
    partition: &tapa_ir::AiePartition,
) -> Result<(report::AieReport, Utf8PathBuf)> {
    const PENDING: &str = "unverified.a";
    run_compiler(runner, job, Some(PENDING))?;
    let report = report::read_mapping(job, partition)?;
    Ok((report, job.graph_dir.join(PENDING)))
}

/// Build a simulator graph, which is published with its manifest.
pub fn compile(runner: &dyn ToolRunner, job: &AieCompileJob) -> Result<()> {
    run_compiler(runner, job, None)
}

fn run_compiler(runner: &dyn ToolRunner, job: &AieCompileJob, archive: Option<&str>) -> Result<()> {
    let mut inv = ToolInvocation::new("aiecompiler")
        .arg(format!("--target={}", job.target.as_str()))
        .arg("--workdir=Work");
    if let Some(archive) = archive {
        inv = inv.arg(format!("--output-archive={archive}"));
    }
    inv = match &job.device {
        AieDevice::Platform(xpfm) => {
            // A platform's .xpfm refers to files under hw/, hw_emu/ and sw/.
            // Stage only an existing descriptor in a named platform directory.
            if let Some(dir) = xpfm
                .parent()
                .filter(|dir| {
                    dir.file_name().is_some() && xpfm.extension() == Some("xpfm") && xpfm.is_file()
                })
                .and_then(|dir| dir.canonicalize_utf8().ok())
                .filter(|dir| dir.file_name().is_some())
            {
                inv.input_arg(ToolValue::prefixed_member("--platform=", dir, xpfm))
            } else {
                inv.arg(ToolValue::prefixed_path("--platform=", xpfm))
            }
        }
        AieDevice::Part(part) => inv.arg(format!("--part={part}")),
    };
    for dir in &job.include_dirs {
        inv = inv.input_arg(ToolValue::prefixed_path("--include=", dir));
    }
    for define in &job.defines {
        let prefix = if define.starts_with("-U") { "" } else { "-D" };
        inv = inv.arg(format!("--Xpreproc={prefix}{define}"));
    }
    if let Some(mhz) = job.pl_freq_mhz {
        inv = inv.arg(format!("--pl-freq={mhz}"));
    }
    if job.pl_control {
        inv = inv.arg("-use-async-rtp-locks=false");
    }
    inv = inv.arg("graph.cpp");
    inv.cwd = Some(job.graph_dir.clone());
    inv.uploads.push(job.graph_dir.clone());
    inv.downloads.push(job.graph_dir.clone());
    run_checked(runner, &inv).map_err(|mut error| {
        if let (AieDevice::Part(_), XilinxError::ToolFailure { stderr, .. }) =
            (&job.device, &mut error)
        {
            if stderr.contains("Unknown command line argument '--part") {
                stderr.push_str(
                    "\nthis aiecompiler has no `--part` (Vitis 2022.2 has none); \
                     name the device with `--platform` instead",
                );
            }
        }
        error
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::process::{MockToolRunner, ToolOutput};

    /// Vitis 2022.2's aiecompiler has no `--part`; its refusal names the
    /// flag that works instead.
    #[test]
    fn a_compiler_without_part_points_at_platform() {
        let dir = tempfile::tempdir().expect("tempdir");
        let job = AieCompileJob::builder()
            .graph_dir(crate::util::utf8(dir.path()))
            .target(AieTarget::X86sim)
            .device(AieDevice::Part("xcvc1902-vsva2197-2MP-e-S".into()))
            .build();
        let runner = MockToolRunner::new();
        runner.push_ok(
            "aiecompiler",
            ToolOutput {
                exit_code: 1,
                stdout: "ERROR: [aiecompiler 77-4469] driver aiecompiler: Unknown command line \
                         argument '--part=xcvc1902-vsva2197-2MP-e-S'."
                    .into(),
                stderr: String::new(),
            },
        );
        let error = compile(&runner, &job).expect_err("2022.2 rejects --part");
        assert!(error.to_string().contains("`--platform`"), "{error}");
    }
}
