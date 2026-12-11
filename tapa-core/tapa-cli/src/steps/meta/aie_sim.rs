//! `tapa compile --aie-sim`: the AI Engine graph of a design, built for
//! `x86simulator` or `aiesimulator` into a package directory the host
//! program runs with `--bitstream=<package>`.
//!
//! The package holds the compiled graph (`Work/`), whose simulation entry
//! point reads the runtime parameters from `rtp.txt`, and `manifest.json`,
//! which tells the runtime how the host's arguments and streams reach it.
//! The runtime's AI Engine simulation backend (`frt`) reads the manifest;
//! the two structs below and its reader are one contract.

use std::path::Path;

use serde::Serialize;
use tapa_ir::{AiePartition, ClockPeriod};
use tapa_xilinx::tools::aie::graph::{runtime_parameters, SimMain};
use tapa_xilinx::tools::aie::{AieDevice, AieTarget};

use crate::aie::{device, host_streams, kernel_args, prepare, GraphBuild, HostStream};
use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work as work_io;

/// The simulator a package is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AieSim {
    /// The functional `x86simulator`.
    X86sim,
    /// The cycle-approximate `aiesimulator`, which needs the AIE licence.
    Aiesim,
}

/// The file naming a directory as a package, and what it says.
const MANIFEST: &str = "manifest.json";

/// Written as a build starts, so that a build that failed partway, which has
/// already replaced whatever was there, can be rerun into the same path.
const BUILD_MARKER: &str = ".tapa-aie-sim-build";

/// Cycles a graph that never returns runs before the host ends it.
const RUN_FOREVER_CYCLES: u64 = 100_000;

#[derive(Serialize)]
struct Manifest {
    /// `x86sim` or `aiesim`.
    simulator: &'static str,
    /// The top scalar arguments, by the kernel argument index the host
    /// sets them at.
    scalars: Vec<ScalarArg>,
    /// The scalar behind each line of `rtp.txt`, in order.
    runtime_parameters: Vec<String>,
    /// The PL <-> AI Engine streams, which the host binds as stream
    /// arguments after the top's own.
    plios: Vec<HostStream>,
    /// The GMIOs of a PL-less top: its own stream arguments, moved a frame
    /// per beat (`beat_words` and `transfer_words` are a frame's words).
    gmios: Vec<HostStream>,
    /// The upper task instances the graph is built with inlined, whose
    /// bodies the host runs itself to bind the streams inside them.
    inlined: Vec<tapa_ir::InlinedInstance>,
    /// The AI Engine tasks' `async_mmap` ports, whose PLIOs the host serves
    /// from its own memory.
    memories: Vec<tapa_ir::MemoryCrossing>,
}

#[derive(Serialize)]
struct ScalarArg {
    index: u32,
    name: String,
}

/// Build the package for `sim` at `output` from the analyzed work dir.
pub fn package(
    sim: AieSim,
    platform: Option<&str>,
    part: Option<&str>,
    clock_period: Option<ClockPeriod>,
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
    let partition =
        AiePartition::derive(&state.graph, tapa_ir::TopFrames::Gmio)?.ok_or_else(|| {
            CliError::InvalidArg("`--aie-sim` needs an AI Engine task; the design has none".into())
        })?;
    // Before the build: it wipes `output` and takes minutes.
    let projected = crate::aie::project_kernel(&state.graph, Some(&partition))?;
    let args = kernel_args(projected.as_ref().unwrap_or(&state.graph))?;
    let manifest = manifest(sim, &state.graph, &partition, &args)?;
    let job = prepare(
        &ctx.work_dir,
        &state.graph,
        &partition,
        &args,
        simulator_graph_build(sim, &output, device(platform, part)?, clock_period),
    )?;
    std::fs::write(output.join(BUILD_MARKER), b"")?;
    ctx.with_tool_runner(|runner| -> Result<()> {
        Ok(tapa_xilinx::tools::aie::compile(runner, &job)?)
    })?;
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| CliError::Report(format!("cannot serialize {MANIFEST}: {e}")))?;
    std::fs::write(output.join(MANIFEST), text)?;
    log::info!(
        "AI Engine {} package written to {}",
        manifest.simulator,
        output.display()
    );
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
    if output.exists() && !output.join(BUILD_MARKER).is_file() && !is_legacy_package(output) {
        return Err(CliError::InvalidArg(format!(
            "`{}` exists and is not an AI Engine simulation package; name a new path",
            output.display()
        )));
    }
    Ok(())
}

/// A package written before [`BUILD_MARKER`] was introduced. Its compiled
/// graph and manifest together distinguish it from an unrelated directory
/// that merely happens to contain a file named `manifest.json`.
fn is_legacy_package(output: &Path) -> bool {
    if !output.join("Work").is_dir() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(output.join(MANIFEST)) else {
        return false;
    };
    let Ok(serde_json::Value::Object(manifest)) = serde_json::from_str(&text) else {
        return false;
    };
    matches!(
        manifest
            .get("simulator")
            .and_then(serde_json::Value::as_str),
        Some("x86sim" | "aiesim")
    ) && ["scalars", "runtime_parameters", "plios", "inlined"]
        .iter()
        .all(|field| {
            manifest
                .get(*field)
                .is_some_and(serde_json::Value::is_array)
        })
        && ["gmios", "memories"]
            .iter()
            .all(|field| manifest.get(*field).is_none_or(serde_json::Value::is_array))
}

fn manifest(
    sim: AieSim,
    graph: &tapa_ir::Graph,
    partition: &AiePartition,
    args: &[(u32, &tapa_ir::Port)],
) -> Result<Manifest> {
    let (plios, gmios) = host_streams(partition, args)?;
    Ok(Manifest {
        simulator: match sim {
            AieSim::X86sim => "x86sim",
            AieSim::Aiesim => "aiesim",
        },
        scalars: args
            .iter()
            .filter(|(_, port)| port.cat.is_scalar())
            .map(|(index, port)| ScalarArg {
                index: *index,
                name: port.name.clone(),
            })
            .collect(),
        runtime_parameters: runtime_parameters(partition),
        plios,
        gmios,
        inlined: tapa_ir::inlined_instances(graph)?,
        memories: tapa_ir::memory_crossings(graph)?,
    })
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
        assert_eq!(
            std::fs::read_to_string(output.join("notes.txt")).expect("sentinel"),
            "mine",
        );

        std::fs::create_dir(output.join("Work")).expect("legacy graph");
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
        .expect("legacy manifest");
        check_replaceable(&output).expect("a legacy package");
    }
}
