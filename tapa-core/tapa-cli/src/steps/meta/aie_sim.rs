//! `tapa compile --aie-sim`: the AI Engine graph of a design, built for
//! `x86simulator` or `aiesimulator` into a package directory the host
//! program runs with `--bitstream=<package>`.
//!
//! The package holds the compiled graph (`Work/`), whose simulation entry
//! point reads the runtime parameters from `rtp.txt`, and `manifest.json`,
//! which tells the runtime how the host's arguments and streams reach it.
//! The runtime's AI Engine simulation backend (`frt`) reads the manifest;
//! [`tapa_ir::aie::package`] defines both ends of this contract.

use std::path::Path;

use tapa_ir::aie::package::{AieSimulation, Manifest, MANIFEST};
use tapa_ir::{AiePartition, ClockPeriod};
use tapa_xilinx::tools::aie::graph::SimMain;
use tapa_xilinx::tools::aie::{AieDevice, AieTarget};

use crate::aie::{device, host_streams, kernel_args, prepare, GraphBuild};
use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work as work_io;
use crate::steps::synth::{platform_info, SynthArgs};

/// The simulator a package is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AieSim {
    /// The functional `x86simulator`.
    X86sim,
    /// The cycle-approximate `aiesimulator`, which needs the AIE licence.
    Aiesim,
}

/// Written as a build starts, so that a build that failed partway, which has
/// already replaced whatever was there, can be rerun into the same path.
const BUILD_MARKER: &str = ".tapa-aie-sim-build";

/// Cycles a graph that never returns runs before the host ends it.
const RUN_FOREVER_CYCLES: u64 = 100_000;

/// Build the package for `sim` at `output` from the analyzed work dir.
pub fn package(
    sim: AieSim,
    synth: &SynthArgs,
    output: Option<&Path>,
    ctx: &CliContext,
) -> Result<()> {
    let output = output.ok_or_else(|| {
        CliError::InvalidArg("`--aie-sim` builds a package at `--output`; name it".to_string())
    })?;
    let output = std::path::absolute(output)?;
    check_replaceable(&output)?;
    let state = work_io::load(&ctx.work_dir)?;
    // The simulators move a PL-less top's frames by GMIO.
    let mut partition =
        AiePartition::derive(&state.graph, tapa_ir::TopFrames::Gmio)?.ok_or_else(|| {
            CliError::InvalidArg("`--aie-sim` needs an AI Engine task; the design has none".into())
        })?;
    let device = device(synth.platform.as_deref(), synth.part_num.as_deref())?;
    if synth.aie_place {
        let part = match &device {
            AieDevice::Part(part) => part.clone(),
            AieDevice::Platform(xpfm) => {
                let dir = xpfm.parent().expect("resolved platform file").to_owned();
                platform_info(&dir, synth)?.part_num
            }
        };
        tapa_floorplan::aie::place(&mut partition, &part)?;
    }
    // Before the build: it wipes `output` and takes minutes.
    let projected = crate::aie::project_kernel(&state.graph, Some(&partition))?;
    let args = kernel_args(projected.as_ref().unwrap_or(&state.graph))?;
    let (plios, gmios) = host_streams(&partition, &args)?;
    let host_tasks = partition.host_tasks(&state.graph)?;
    let (job, runtime_parameters) = prepare(
        &ctx.work_dir,
        &state.graph,
        &partition,
        &args,
        simulator_graph_build(sim, &output, device, synth.clock_period),
    )?;
    std::fs::write(output.join(BUILD_MARKER), b"")?;
    ctx.with_tool_runner(|runner| -> Result<()> {
        Ok(tapa_xilinx::tools::aie::compile(runner, &job)?)
    })?;
    if job.target == AieTarget::Hw && partition.kernels.iter().any(|k| k.location.is_some()) {
        tapa_xilinx::tools::aie::report::read_mapping(&job, &partition)?;
    }
    let manifest = Manifest {
        simulator: match sim {
            AieSim::X86sim => AieSimulation::Live,
            AieSim::Aiesim => AieSimulation::Replay,
        },
        runtime_parameters,
        plios,
        gmios,
        host_tasks,
    };
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| CliError::Report(format!("cannot serialize {MANIFEST}: {e}")))?;
    std::fs::write(output.join(MANIFEST), text)?;
    log::info!("AI Engine {sim:?} package written to {}", output.display());
    Ok(())
}

fn simulator_graph_build(
    sim: AieSim,
    output: &Path,
    device: AieDevice,
    clock_period: Option<ClockPeriod>,
) -> GraphBuild {
    GraphBuild {
        dir: crate::util::utf8(output),
        target: match sim {
            AieSim::X86sim => AieTarget::X86sim,
            AieSim::Aiesim => AieTarget::Hw,
        },
        device,
        pl_freq_mhz: clock_period.map(|period| 1000.0 / period.nanoseconds()),
        pl_control: false,
        sim: Some(SimMain {
            cycles: RUN_FOREVER_CYCLES,
        }),
    }
}

/// The build wipes its directory, so it may only replace what a build wrote:
/// a package, or the remains of a build that failed.
fn check_replaceable(output: &Path) -> Result<()> {
    if output.try_exists()?
        && !output
            .join(BUILD_MARKER)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err(CliError::InvalidArg(format!(
            "`{}` has no {BUILD_MARKER} marker from an AI Engine simulation build; name a new path",
            output.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_clock_sets_the_simulator_graph_plio_frequency() {
        let build = simulator_graph_build(
            AieSim::X86sim,
            Path::new("package"),
            AieDevice::Part("xcvc1902-test".to_string()),
            Some(ClockPeriod::from_picoseconds(3_200)),
        );
        assert_eq!(build.pl_freq_mhz, Some(312.5));
    }

    /// A build replaces only what a build wrote: a finished package, or the
    /// remains of one that failed (a kernel that did not compile), which the
    /// user reruns into the same path once fixed. Anything else is kept.
    #[test]
    fn a_failed_build_may_be_rerun_in_place_but_other_directories_are_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("pkg");
        check_replaceable(&output).expect("a new path");
        std::fs::create_dir(&output).expect("mkdir");
        std::fs::write(output.join("notes.txt"), "mine").expect("user file");
        check_replaceable(&output).expect_err("a directory no build wrote");
        std::fs::write(output.join(BUILD_MARKER), b"").expect("marker");
        check_replaceable(&output).expect("a failed build");
        std::fs::remove_file(output.join(BUILD_MARKER)).expect("rm marker");
        std::fs::write(output.join(MANIFEST), "{}").expect("manifest");
        check_replaceable(&output).expect_err("an arbitrary manifest is not a package");
        std::fs::create_dir(output.join("Work")).expect("compiled graph");
        std::fs::write(
            output.join(MANIFEST),
            r#"{
              "simulator": "x86sim",
              "scalars": [],
              "runtime_parameters": [],
              "plios": [],
              "inlined": []
            }"#,
        )
        .expect("simulator manifest");
        check_replaceable(&output).expect_err("even a plausible package needs the marker");
        assert_eq!(
            std::fs::read_to_string(output.join("notes.txt")).expect("sentinel"),
            "mine"
        );
        std::fs::write(output.join(BUILD_MARKER), b"").expect("marker");
        check_replaceable(&output).expect("a completed build");
    }
}
