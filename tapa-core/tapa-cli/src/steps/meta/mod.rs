//! Composite CLI commands.
//!
//! `tapa compile` materializes the union of its constituent commands'
//! flag surfaces by flattening the underlying `Args` structs.

pub mod aie_sim;

use clap::Parser;

use crate::context::CliContext;
use crate::error::Result;
use crate::steps::{analyze, pack, synth};

// ---------------------------------------------------------------------
// `compile` = analyze + synth + pack
// ---------------------------------------------------------------------
//
// No flag conflicts among analyze / synth / pack so we flatten directly.

#[derive(Debug, Parser)]
#[command(
    name = "compile",
    about = "Compile a TAPA program to a hardware design (analyze + synth + pack)."
)]
pub struct CompileArgs {
    #[command(flatten)]
    pub analyze: analyze::AnalyzeArgs,
    #[command(flatten)]
    pub synth: synth::SynthArgs,
    #[command(flatten)]
    pub pack: pack::PackArgs,
    /// Build only the AI Engine graph, as a package at `--output` for this
    /// simulator: the host program runs it with `--bitstream=<package>`,
    /// running its PL tasks in software beside it.
    #[arg(long, value_enum, value_name = "SIMULATOR")]
    pub aie_sim: Option<aie_sim::AieSim>,
}

pub fn run_compile_composite(args: &CompileArgs, ctx: &CliContext) -> Result<()> {
    let state = analyze::run(&args.analyze, ctx)?;
    if let Some(sim) = args.aie_sim {
        return aie_sim::package(sim, args, ctx, &state.graph);
    }
    let state = synth::run(&args.synth, ctx, state)?;
    pack::run_from(&args.pack, ctx, Some(state))
}
