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

use std::path::Path;

use clap::{Parser, Subcommand};
use tapa_ir::WorkState;

use crate::context::CliContext;
use crate::error::{CliError, Result};
use crate::state::work as work_io;
use crate::steps::{analyze, floorplan, gcc, link, meta, pack, synth, version};
use crate::update;

/// A pipeline step paired with its concrete arguments.
#[derive(Clone, Copy)]
pub(crate) enum PipelineStep<'a> {
    Analyze(&'a analyze::AnalyzeArgs),
    Synth(&'a synth::SynthArgs),
    Floorplan(&'a floorplan::FloorplanArgs),
    Pack(&'a pack::PackArgs),
}

impl PipelineStep<'_> {
    /// Whether this step has a prerequisite to check at all. A step without
    /// one never pays for a work-state load.
    fn has_prerequisites(self) -> bool {
        matches!(self, Self::Floorplan(_) | Self::Pack(_))
    }

    /// Check this step's prerequisites against an already-loaded state.
    fn check(self, state: &WorkState, state_path: &Path) -> Result<()> {
        match self {
            // Placement needs the per-task areas synthesis records.
            Self::Floorplan(_) if !state.flow.synthed => Err(CliError::Floorplan(
                "run `synth` before `floorplan`: the placement needs per-task areas".to_string(),
            )),
            Self::Pack(_) if !state.flow.synthed => Err(CliError::MissingState {
                name: "completed synthesis (run `tapa synth` first)".to_string(),
                path: state_path.to_path_buf(),
            }),
            // An RTL overlay applied after placement would no longer match the
            // cell names the floorplan constrains.
            Self::Pack(args) if state.floorplan.is_some() && !args.custom_rtl.is_empty() => {
                Err(CliError::InvalidArg(
                    "`--custom-rtl` cannot modify RTL after floorplanning; omit it or rerun \
                     synthesis and packaging without the active floorplan"
                        .to_string(),
                ))
            }
            Self::Analyze(_) | Self::Synth(_) | Self::Floorplan(_) | Self::Pack(_) => Ok(()),
        }
    }
}

/// Check a pipeline step's prerequisites before dispatch.
pub(crate) fn validate_pipeline_step(step: PipelineStep<'_>, ctx: &CliContext) -> Result<()> {
    if !step.has_prerequisites() {
        return Ok(());
    }
    let state = work_io::load(&ctx.work_dir)?;
    step.check(&state, &work_io::path_in(&ctx.work_dir))
}

/// Validate and dispatch one pipeline step through the shared machinery.
pub(crate) fn run_pipeline_step(step: PipelineStep<'_>, ctx: &CliContext) -> Result<()> {
    validate_pipeline_step(step, ctx)?;
    match step {
        PipelineStep::Analyze(args) => analyze::run(args, ctx),
        PipelineStep::Synth(args) => synth::run(args, ctx),
        PipelineStep::Floorplan(args) => floorplan::run(args, ctx),
        PipelineStep::Pack(args) => pack::run(args, ctx),
    }
}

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

    /// Dispatch a single step's side-effecting body. Called only
    /// after the whole chain has been parsed and validated.
    pub fn run(self, ctx: &mut CliContext) -> Result<()> {
        match self {
            Self::Link(step) => link::run(&step.args, ctx),
            Self::Analyze(step) => run_pipeline_step(PipelineStep::Analyze(&step.args), ctx),
            Self::Synth(step) => run_pipeline_step(PipelineStep::Synth(&step.args), ctx),
            Self::Floorplan(step) => run_pipeline_step(PipelineStep::Floorplan(&step.args), ctx),
            Self::Pack(step) => run_pipeline_step(PipelineStep::Pack(&step.args), ctx),
            Self::Compile(step) => meta::run_compile_composite(&step.args, ctx),
            Self::Gpp(args) => gcc::run(&args, ctx),
            Self::Version(step) => version::run(&step.args, ctx),
            Self::Update(step) => update::run_update(&step.args, ctx),
            Self::UpdateCheck(_) => {
                update::run_update_check();
                Ok(())
            }
        }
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

    fn work_state(synthed: bool, floorplanned: bool) -> WorkState {
        let mut state = WorkState::new(tapa_ir::TaskGraph {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: tapa_ir::Target::XilinxVitis,
            tasks: std::collections::BTreeMap::new(),
            cflags: Vec::new(),
        });
        state.flow.synthed = synthed;
        if floorplanned {
            state.floorplan = Some(crate::testutil::mock_floorplan_result(
                "test-device",
                (1, 1),
            ));
        }
        state
    }

    fn pack_args(custom_rtl: &[&str]) -> pack::PackArgs {
        pack::PackArgs {
            output: None,
            custom_rtl: custom_rtl.iter().map(std::path::PathBuf::from).collect(),
        }
    }

    fn check(step: PipelineStep<'_>, state: &WorkState) -> Result<()> {
        step.check(state, Path::new("/work/tapa.json"))
    }

    #[test]
    fn analyze_and_synth_state_no_prerequisites() {
        let args =
            analyze::AnalyzeArgs::parse_from(["analyze", "--input", "vadd.cpp", "--top", "Top"]);
        assert!(!PipelineStep::Analyze(&args).has_prerequisites());
        let args = synth::SynthArgs::parse_from(["synth"]);
        assert!(!PipelineStep::Synth(&args).has_prerequisites());
    }

    #[test]
    fn floorplan_requires_completed_synthesis() {
        let args = floorplan::FloorplanArgs::parse_from(["floorplan"]);
        let step = PipelineStep::Floorplan(&args);
        assert!(step.has_prerequisites());
        check(step, &work_state(true, false)).expect("completed synthesis must satisfy floorplan");
        let error = check(step, &work_state(false, false)).expect_err("floorplan needs synthesis");
        assert!(matches!(
            error,
            CliError::Floorplan(ref message)
                if message == "run `synth` before `floorplan`: the placement needs per-task areas"
        ));
    }

    #[test]
    fn pack_requires_completed_synthesis() {
        let args = pack_args(&[]);
        let step = PipelineStep::Pack(&args);
        assert!(step.has_prerequisites());
        check(step, &work_state(true, false)).expect("completed synthesis must satisfy pack");
        let error = check(step, &work_state(false, false)).expect_err("pack needs synthesis");
        assert!(matches!(
            error,
            CliError::MissingState { ref name, ref path }
                if name == "completed synthesis (run `tapa synth` first)"
                    && path == Path::new("/work/tapa.json")
        ));
    }

    #[test]
    fn pack_rejects_custom_rtl_only_after_floorplanning() {
        let no_overlay = pack_args(&[]);
        check(PipelineStep::Pack(&no_overlay), &work_state(true, true))
            .expect("floorplan without custom RTL must be accepted");

        let overlay = pack_args(&["replacement.v"]);
        check(PipelineStep::Pack(&overlay), &work_state(true, false))
            .expect("custom RTL without a floorplan must be accepted");

        let error = check(PipelineStep::Pack(&overlay), &work_state(true, true))
            .expect_err("custom RTL must not modify floorplanned RTL");
        assert!(matches!(
            error,
            CliError::InvalidArg(ref message)
                if message == "`--custom-rtl` cannot modify RTL after floorplanning; omit it or rerun synthesis and packaging without the active floorplan"
        ));
    }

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
