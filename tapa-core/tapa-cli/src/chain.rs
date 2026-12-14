//! Chained-subcommand dispatcher.
//!
//! `tapa analyze … synth … pack …` runs the three steps in order with
//! per-step flags delimited by the next subcommand name. clap has no
//! native chained-group derive, so each step's `Args` struct uses
//! `trailing_var_arg = true` to capture everything after its own flag
//! surface; the captured suffix is re-parsed here as the next [`Step`].
//!
//! This keeps clap responsible for option-arity decisions: a flag value
//! that happens to equal a subcommand name (e.g. `--top synth`) is
//! consumed by clap as the flag value, never as a chunk boundary.

use clap::{Parser, Subcommand};

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work;
use crate::steps::{analyze, floorplan, gcc, link, meta, pack, synth, version};
use crate::update;

/// One step's flags and the remaining argv, parsed as the next step.
#[derive(Debug, clap::Args)]
pub struct ChainTail<T: clap::Args> {
    #[command(flatten)]
    pub args: T,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    pub chain_tail: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Step {
    /// Link a packaged TAPA kernel for its persisted Vitis or SLASH target.
    Link(ChainTail<link::LinkArgs>),
    /// Analyze TAPA program and store the program description.
    Analyze(ChainTail<analyze::AnalyzeArgs>),
    /// Synthesize the TAPA program into RTL.
    Synth(ChainTail<synth::SynthArgs>),
    /// Coarse-grained floorplan the synthesized design.
    Floorplan(ChainTail<floorplan::FloorplanArgs>),
    /// Pack the generated RTL into an `.xo` or `.zip` package.
    Pack(ChainTail<pack::PackArgs>),
    /// Compile a TAPA program (analyze + synth + pack) in one invocation.
    Compile(Box<ChainTail<meta::CompileArgs>>),
    /// Invoke g++ with TAPA include and library paths.
    ///
    /// Terminal: `g++`'s own `trailing_var_arg` already consumes any
    /// tokens that follow, so chaining a subsequent subcommand after
    /// `g++` is not supported.
    #[command(name = "g++")]
    Gpp(gcc::GccArgs),
    /// Print TAPA version to standard output.
    Version(ChainTail<version::VersionArgs>),
    /// Update TAPA to the latest release, replacing the current
    /// installation in place.
    #[command(visible_alias = "upgrade")]
    Update(ChainTail<update::UpdateArgs>),
    /// Fetch the latest release tag and refresh the cached check
    /// result. Spawned detached by the automatic update check.
    #[command(name = "update-check", hide = true)]
    UpdateCheck(ChainTail<update::UpdateCheckArgs>),
}

/// Standalone parser for re-parsing the trailing chain.
#[derive(Debug, Parser)]
#[command(
    bin_name = "tapa",
    no_binary_name = true,
    disable_help_subcommand = true
)]
struct ChainParser {
    #[command(subcommand)]
    step: Step,
}

impl Step {
    /// Parse the whole chain before creating the work directory or
    /// bootstrapping remote tools, including when a later step requests help.
    pub fn parse_chain(mut self) -> Result<Vec<Self>> {
        let mut steps = Vec::new();
        loop {
            let tail = self.take_tail();
            steps.push(self);
            if tail.is_empty() {
                break;
            }
            self = parse_chain_tail(tail)?;
        }
        // Replacing the running tool cannot compose with compiler work:
        // a step chained after `update` would run under the binary image
        // the update just replaced, and one chained before it
        // makes the same commands position-dependent. `g++` sets the
        // precedent for a terminal step.
        if steps.len() > 1
            && steps
                .iter()
                .any(|step| matches!(step, Self::Update(_) | Self::UpdateCheck(_)))
        {
            return Err(CliError::InvalidArg(
                "`tapa update` cannot be chained with other steps; run it alone".to_owned(),
            ));
        }
        Ok(steps)
    }

    /// Whether this step keeps state in the work directory, which `main`
    /// then creates; `version`, `g++` and the update flow never touch it.
    #[must_use]
    pub const fn uses_work_dir(&self) -> bool {
        matches!(
            self,
            Self::Link(_)
                | Self::Analyze(_)
                | Self::Synth(_)
                | Self::Floorplan(_)
                | Self::Pack(_)
                | Self::Compile(_)
        )
    }

    fn take_tail(&mut self) -> Vec<String> {
        std::mem::take(match self {
            Self::Link(step) => &mut step.chain_tail,
            Self::Analyze(step) => &mut step.chain_tail,
            Self::Synth(step) => &mut step.chain_tail,
            Self::Floorplan(step) => &mut step.chain_tail,
            Self::Pack(step) => &mut step.chain_tail,
            Self::Compile(step) => &mut step.chain_tail,
            Self::Version(step) => &mut step.chain_tail,
            Self::Update(step) => &mut step.chain_tail,
            Self::UpdateCheck(step) => &mut step.chain_tail,
            Self::Gpp(_) => return Vec::new(),
        })
    }

    /// Dispatch a single step after argument validation.
    pub fn run(self, ctx: &mut CliContext) -> Result<()> {
        Self::run_chain([self], ctx)
    }

    /// Hand the just-published snapshot to the next compiler step. Taking
    /// it on every iteration prevents reuse across unrelated commands.
    pub fn run_chain(steps: impl IntoIterator<Item = Self>, ctx: &CliContext) -> Result<()> {
        let mut published = None;
        for step in steps {
            let previous = published
                .take()
                .filter(|_| matches!(step, Self::Synth(_) | Self::Floorplan(_) | Self::Pack(_)));
            match step {
                Self::Link(step) => link::run(&step.args, ctx)?,
                Self::Analyze(step) => published = Some(analyze::run(&step.args, ctx)?),
                Self::Synth(step) => {
                    let state = work::resume(&ctx.work_dir, previous)?;
                    published = Some(synth::run(&step.args, ctx, state)?);
                }
                Self::Floorplan(step) => {
                    published = Some(floorplan::run_from(&step.args, ctx, previous)?);
                }
                Self::Pack(step) => {
                    let state = work::resume(&ctx.work_dir, previous)?;
                    pack::package(&step.args, ctx, state)?;
                }
                Self::Compile(step) => meta::run_compile_composite(&step.args, ctx)?,
                Self::Gpp(args) => gcc::run(&args, ctx)?,
                Self::Version(step) => version::run(&step.args, ctx)?,
                Self::Update(step) => update::run_update(&step.args, ctx)?,
                Self::UpdateCheck(_) => update::run_update_check(),
            }
        }
        Ok(())
    }
}

fn parse_chain_tail(tail: Vec<String>) -> Result<Step> {
    let parsed = ChainParser::try_parse_from(tail).map_err(|e| {
        if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp) {
            // `--help` in the chain tail is a graceful exit handled the
            // same way as the top-level parser. ChainParser declares no
            // version metadata, so clap never reports DisplayVersion here.
            let _ = e.print();
            std::process::exit(0);
        }
        CliError::ClapParse {
            step: "<chain>".to_string(),
            message: e.to_string(),
        }
    })?;
    Ok(parsed.step)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::globals::Cli;

    fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("tapa").chain(args.iter().copied()))
    }

    #[test]
    fn three_step_chain_parses() {
        let cli = parse(&[
            "analyze",
            "--input",
            "vadd.cpp",
            "--top",
            "VecAdd",
            "synth",
            "--platform",
            "xilinx_u250",
            "pack",
            "--output",
            "vadd.xo",
        ])
        .expect("3-step chain must parse");
        match cli.step {
            Some(Step::Analyze(step)) => {
                assert_eq!(step.args.top, "VecAdd");
                assert_eq!(step.chain_tail.first().map(String::as_str), Some("synth"));
            }
            other => panic!("expected Analyze, got {other:?}"),
        }
    }

    #[test]
    fn flag_value_equal_to_subcommand_name_is_not_a_boundary() {
        // `synth` is the value of `--top`, not a chained subcommand
        // boundary.
        let cli = parse(&[
            "analyze", "--input", "a.cpp", "--top", "synth", "pack", "--output", "out.xo",
        ])
        .expect("flag value `synth` must not boundary the chunk");
        match cli.step {
            Some(Step::Analyze(step)) => {
                assert_eq!(step.args.top, "synth");
                assert_eq!(step.chain_tail.first().map(String::as_str), Some("pack"));
            }
            other => panic!("expected Analyze, got {other:?}"),
        }
    }

    #[test]
    fn global_flag_value_equal_to_subcommand_name_is_not_a_boundary() {
        let cli = parse(&["--work-dir", "synth", "version"])
            .expect("global `--work-dir synth` must not boundary on subcommand name");
        assert_eq!(
            cli.globals.work_dir.display().to_string(),
            "synth",
            "the literal `synth` must be captured as the work-dir value",
        );
        assert!(matches!(cli.step, Some(Step::Version(_))));
    }

    #[test]
    fn unknown_first_token_errors() {
        let err = parse(&["bogus-subcommand"]).expect_err("unknown subcommand fails");
        assert!(
            err.to_string().contains("unrecognized")
                || err.to_string().contains("invalid")
                || err.to_string().contains("unexpected"),
            "error must point at the bad token; got `{err}`",
        );
    }

    #[test]
    fn analyze_synth_chain() {
        let cli = parse(&[
            "analyze",
            "--input",
            "a.cpp",
            "--top",
            "T",
            "synth",
            "--platform",
            "p",
        ])
        .unwrap();
        match cli.step {
            Some(Step::Analyze(step)) => {
                assert_eq!(step.chain_tail, ["synth", "--platform", "p"]);
            }
            other => panic!("expected Analyze, got {other:?}"),
        }
    }

    #[test]
    fn version_subcommand_alone() {
        let cli = parse(&["version"]).unwrap();
        assert!(matches!(cli.step, Some(Step::Version(_))));
    }

    #[test]
    fn no_subcommand_yields_none() {
        let cli = parse(&[]).unwrap();
        assert!(cli.step.is_none());
    }

    #[test]
    fn gcc_swallows_following_subcommand_tokens() {
        let cli = parse(&["g++", "-O2", "main.cpp", "-o", "main", "version"]).unwrap();
        match cli.step {
            Some(Step::Gpp(args)) => {
                assert!(args.argv.contains(&"version".to_string()));
            }
            other => panic!("expected Gpp, got {other:?}"),
        }
    }

    #[test]
    fn compile_exposes_unioned_flag_surface() {
        let cli = parse(&[
            "compile",
            "--input",
            "a.cpp",
            "--top",
            "T",
            "--platform",
            "p",
            "--output",
            "out.xo",
        ])
        .expect("compile must accept the unioned flag surface");
        match cli.step {
            Some(Step::Compile(step)) => {
                let args = step.args;
                assert_eq!(args.analyze.top, "T");
                assert_eq!(args.synth.platform.as_deref(), Some("p"));
                assert_eq!(
                    args.pack.output.as_ref().map(|p| p.display().to_string()),
                    Some("out.xo".to_string()),
                );
            }
            other => panic!("expected Compile, got {other:?}"),
        }
    }
}
