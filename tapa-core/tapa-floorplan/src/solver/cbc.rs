//! The CBC backend: solve an [`LpModel`] by spawning the external `cbc` MILP
//! solver, mirroring PuLP's `PULP_CBC_CMD`.
//!
//! `cbc` is a runtime dependency discovered on `PATH` (or via the `TAPA_CBC`
//! override), not vendored or linked. It exits `0` for both feasible and
//! infeasible models and writes the status as the first line of its solution
//! file, so the backend keys off that line rather than the exit code.

use std::path::PathBuf;
use std::process::Command;

use crate::solver::lp_writer::column_digits;
use crate::solver::model::LpModel;
use crate::solver::solve::{
    scaled_tolerance, LpSolution, LpStatus, SolveOpts, Solver, SolverError,
};
use crate::solver::SolverError::BadOutput;

/// Tuned CBC options for deterministic floorplanning solves.
/// Keep CBC's default preprocessing. Forcing `aggregate` corrupts memory in
/// CBC 2.9.9 on both placement and refinement models.
const TUNED_OPTIONS: &[&str] = &[
    "-cuts",
    "ifmove",
    "-heuristics",
    "off",
    "-strongBranching",
    "5",
    "-trustPseudoCosts",
    "6",
];

/// A [`Solver`] backed by the external `cbc` binary.
#[derive(Debug, Clone)]
pub struct CbcSolver {
    program: String,
}

impl CbcSolver {
    /// A solver invoking `cbc` from `PATH`, or the `TAPA_CBC` override.
    #[allow(
        clippy::new_without_default,
        reason = "a Default impl delegating to `new` had no call sites; the default program is discovered from the environment, not a type-level constant"
    )]
    #[must_use]
    pub fn new() -> Self {
        let program = std::env::var("TAPA_CBC").unwrap_or_else(|_| "cbc".to_string());
        Self { program }
    }
}

impl Solver for CbcSolver {
    fn solve(&self, model: &LpModel, opts: &SolveOpts) -> Result<LpSolution, SolverError> {
        opts.validate()?;
        let dir = tempfile::tempdir().map_err(|source| self.spawn_err(source))?;
        let lp_path = dir.path().join("model.lp");
        let sol_path = dir.path().join("model.sol");
        std::fs::write(&lp_path, model.solver_input()?).map_err(|source| self.spawn_err(source))?;

        let output = self
            .command(&lp_path, &sol_path, opts)
            .output()
            .map_err(|source| self.spawn_err(source))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            return Err(SolverError::ToolFailure {
                status: output.status.code().unwrap_or(-1),
                stderr: detail.into_owned(),
            });
        }

        let sol_text = std::fs::read_to_string(&sol_path).map_err(|source| {
            BadOutput(format!(
                "CBC did not produce a readable solution file: {source}"
            ))
        })?;
        validate_solution(parse_sol(model.num_vars(), &sol_text)?, model)
    }
}

impl CbcSolver {
    fn spawn_err(&self, source: std::io::Error) -> SolverError {
        SolverError::Spawn {
            program: self.program.clone(),
            source,
        }
    }

    /// Build the `cbc <lp> [opts] -solve -solution <sol>` invocation.
    fn command(&self, lp_path: &PathBuf, sol_path: &PathBuf, opts: &SolveOpts) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.arg(lp_path);
        // CBC defaults to serial execution. Even `-threads 1` starts the
        // parallel search machinery and a worker beside the main thread.
        if let Some(threads) = opts.threads.filter(|&n| n > 1) {
            cmd.arg("-threads").arg(threads.to_string());
        }
        if let Some(limit) = opts.time_limit {
            cmd.arg("-sec").arg(limit.as_secs_f64().to_string());
        }
        if let Some(gap) = opts.mip_gap_abs {
            cmd.arg("-allowableGap").arg(gap.to_string());
        }
        cmd.args(TUNED_OPTIONS);
        // PuLP requests `all`: unlike CBC's sparse `normal` format, this emits
        // every column (including zero-valued binaries), allowing completeness
        // checks to distinguish an omitted value from zero.
        cmd.arg("-printingOptions").arg("all");
        cmd.arg("-solve").arg("-solution").arg(sol_path);
        cmd
    }
}

/// CBC versions differ on including the objective constant in the header.
/// Check both conventions against one validated assignment and always
/// return the full model cost, including when the two agree within tolerance.
fn validate_solution(mut solution: LpSolution, model: &LpModel) -> Result<LpSolution, SolverError> {
    if solution.is_found() {
        let objective = solution.checked_objective(model)?;
        let reported = solution.objective;
        if ![reported, reported + model.objective.constant]
            .into_iter()
            .any(|value| {
                value.is_finite()
                    && (objective - value).abs() <= scaled_tolerance([objective, value])
            })
        {
            return Err(SolverError::InvalidSolution(format!(
                "reported objective {reported} does not match evaluated objective {objective}",
            )));
        }
        solution.objective = objective;
    }
    Ok(solution)
}

/// Parse a CBC `.sol` file: a status/objective header followed by row-activity
/// and model-variable `<index> <name> <value> <dual>` lines.
fn parse_sol(columns: usize, text: &str) -> Result<LpSolution, SolverError> {
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| BadOutput("empty solution file".into()))?;

    if header.trim().is_empty() {
        return Err(BadOutput("empty solution-file header".into()));
    }

    let lower = header.to_ascii_lowercase();
    let reported = lower.split_once("objective value");
    let status = if lower.starts_with("optimal") {
        LpStatus::Optimal
    } else if lower.starts_with("infeasible") || lower.starts_with("integer infeasible") {
        LpStatus::Infeasible
    } else if lower.starts_with("unbounded") {
        LpStatus::Unbounded
    } else if lower.starts_with("stopped") {
        if lower.contains("no integer solution") || reported.is_none() {
            LpStatus::NotSolved
        } else {
            LpStatus::Feasible
        }
    } else {
        return Err(BadOutput(format!(
            "unrecognized CBC status header `{header}`"
        )));
    };

    let parsed = reported.and_then(|(_, text)| text.split_whitespace().next()?.parse::<f64>().ok());
    let objective = match parsed {
        Some(value) if value.is_finite() => value,
        Some(_) => return Err(BadOutput("CBC reported a non-finite objective".into())),
        None if status.has_incumbent() => {
            return Err(BadOutput(format!(
                "CBC reported an incumbent without an objective: `{header}`",
            )))
        }
        None => 0.0,
    };

    // Check row activities too. Column names xN supply the model index
    // even when CBC lists the variables in another order.
    let mut values = vec![None; columns];
    for (number, line) in (2_usize..).zip(lines) {
        let invalid = |msg| BadOutput(format!("invalid CBC value on line {number}: {msg}"));
        let mut tokens = line.split_whitespace();
        let Some(first) = tokens.next() else { continue };
        let mut field = |kind| {
            tokens
                .next()
                .ok_or_else(|| invalid(format!("missing {kind}")))
        };
        let index = if first == "**" {
            field("column index")?
        } else {
            first
        };
        index
            .parse::<u32>()
            .map_err(|_| invalid(format!("invalid column index `{index}`")))?;
        let name = field("variable name")?;
        let token = field("variable value")?;
        let value = token
            .parse::<f64>()
            .map_err(|_| invalid(format!("invalid value `{token}` for `{name}`")))?;
        if !value.is_finite() {
            return Err(invalid(format!("non-finite value `{value}` for `{name}`")));
        }
        let Some(id) = column_digits(name) else {
            continue;
        };
        let unexpected = || {
            invalid(format!(
                "unexpected variable {name} for a {columns}-variable model"
            ))
        };
        let id = id.parse::<usize>().map_err(|_| unexpected())?;
        let slot = values.get_mut(id).ok_or_else(unexpected)?;
        if slot.replace(value).is_some() {
            return Err(BadOutput(format!(
                "CBC listed variable x{id} more than once"
            )));
        }
    }
    Ok(LpSolution {
        status,
        objective,
        values,
    })
}

/// Fail a solver test when the CBC binary is not installed.
///
/// CBC is a hard build requirement for tapa-floorplan's test suite; these
/// tests never silently skip.
#[cfg(test)]
pub fn missing_cbc() -> ! {
    panic!(
        "`cbc` was not found on PATH: the CBC solver is required to test \
         tapa-floorplan (Debian/Ubuntu: `sudo apt install coinor-cbc`)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::model::{Comparison, LinExpr, LpModel, LpVar};

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn parse_sol_reads_status_objective_and_values() {
        let text = "\
Optimal - objective value 12.00000000
      0 x0                     4                       3
      1 x1                     0                       2
";
        let sol = parse_sol(2, text).expect("parse");
        assert_eq!(sol.status, LpStatus::Optimal);
        assert!(approx(sol.objective, 12.0));
        assert!(approx(sol.value(LpVar(0)).unwrap(), 4.0));
        assert!(approx(sol.value(LpVar(1)).unwrap(), 0.0));
    }

    #[test]
    fn parse_sol_distinguishes_verified_incumbent_status() {
        let infeasible = "Infeasible - objective value 2.0\n";
        let incumbent = "Stopped on time - objective value 1.0\n0 x0 1 0\n";
        let relaxation = "Stopped on time (no integer solution - continuous used) \
            - objective value 0.5\n0 x0 0.5 0\n";
        for (text, status, found) in [
            (infeasible, LpStatus::Infeasible, false),
            (incumbent, LpStatus::Feasible, true),
            (relaxation, LpStatus::NotSolved, false),
        ] {
            let sol = parse_sol(1, text).expect("solver output");
            assert_eq!(sol.status, status);
            assert_eq!(sol.is_found(), found);
        }
    }

    #[test]
    fn parse_sol_rejects_malformed_or_ambiguous_output() {
        parse_sol(1, "surprisingly good - objective value 1\n").expect_err("unknown status");
        parse_sol(1, "Optimal - objective value nope\n").expect_err("invalid objective");
        parse_sol(1, "Optimal - objective value 1\n0 x0 nope 0\n").expect_err("invalid value");
        parse_sol(1, "Optimal - objective value 1\n0 x0 1 0\n1 x0 1 0\n")
            .expect_err("duplicate variable");
        // An oversized xN cannot be a row label. Reject it even if all
        // actual columns are present.
        for label in ["x1", "x4294967296", "x18446744073709551616"] {
            let text = format!("Optimal - objective value 1\n0 x0 1 0\n1 {label} 1 0\n");
            assert!(parse_sol(1, &text).unwrap_err().to_string().contains(label));
        }
    }

    #[test]
    fn command_preserves_serial_and_parallel_solve_options() {
        let args = |threads| {
            let opts = SolveOpts {
                threads,
                mip_gap_abs: Some(0.001),
                ..SolveOpts::default()
            };
            CbcSolver::new()
                .command(
                    &PathBuf::from("model.lp"),
                    &PathBuf::from("model.sol"),
                    &opts,
                )
                .get_args()
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        };
        let serial = args(Some(1));
        assert_eq!(serial, args(None));
        assert!(!serial.iter().any(|arg| arg == "-threads"));
        assert!(!serial.iter().any(|arg| arg == "-preprocess"));
        assert!(args(Some(4))
            .windows(2)
            .any(|pair| pair == ["-threads", "4"]));
        assert!(serial
            .windows(2)
            .any(|pair| pair == ["-allowableGap", "0.001"]));
        assert!(serial
            .windows(2)
            .any(|pair| pair == ["-printingOptions", "all"]));
    }

    #[test]
    fn invalid_options_are_rejected_before_solver_launch() {
        let model = LpModel::new();
        let opts = SolveOpts {
            time_limit: Some(std::time::Duration::ZERO),
            ..SolveOpts::default()
        };
        let error = CbcSolver {
            program: "this-program-must-not-run".into(),
        }
        .solve(&model, &opts)
        .expect_err("zero time limit");
        assert!(matches!(error, SolverError::InvalidOptions(_)));
    }

    #[test]
    fn all_column_output_ignores_rows_but_requires_every_variable() {
        let mut model = LpModel::new();
        let selected = model.add_binary("selected");
        let zero = model.add_binary("zero");
        model.set_objective(LinExpr::sum([(1.0, selected)]));
        model.add_constraint(
            "selected",
            LinExpr::sum([(1.0, selected)]),
            Comparison::Eq,
            1.0,
        );

        let mut complete = parse_sol(
            model.num_vars(),
            "Optimal - objective value 1\n\
             0 selected 1 0\n\
             0 x1 0 0\n\
             1 x0 1 1\n",
        )
        .expect("all-column output");
        complete
            .checked_objective(&model)
            .expect("valid complete result");
        assert!(approx(complete.value(zero).unwrap(), 0.0));

        let mut incomplete = parse_sol(
            model.num_vars(),
            "Optimal - objective value 1\n\
             0 selected 1 0\n\
             0 x0 1 1\n",
        )
        .expect("syntactically valid but incomplete output");
        assert_eq!(incomplete.value(zero), None);
        assert!(matches!(
            incomplete.checked_objective(&model),
            Err(SolverError::InvalidSolution(_))
        ));
    }

    fn affine_model(coefficient: f64) -> (LpModel, LpVar) {
        let mut model = LpModel::new();
        let x = model.add_binary("x");
        model.set_objective(LinExpr::sum([(coefficient, x)]).plus_constant(1.0));
        (model, x)
    }

    #[test]
    fn objective_header_accepts_affine_constant_conventions() {
        let read = |coefficient, reported| {
            let (model, _) = affine_model(coefficient);
            let text = format!("Optimal - objective value {reported}\n0 x0 1 0\n");
            validate_solution(parse_sol(1, &text).expect("parse"), &model)
        };
        // Always return the full objective, even when the omitted
        // constant lies inside the reporting tolerance.
        for (coefficient, reported) in [(2.0, 2.0), (2.0, 3.0), (2_000_000.0, 2_000_000.0)] {
            let solution = read(coefficient, reported).expect("valid objective convention");
            assert!(approx(solution.objective, coefficient + 1.0));
        }
        assert!(matches!(
            read(2.0, 4.0),
            Err(SolverError::InvalidSolution(_))
        ));
    }

    #[test]
    fn negated_minimize_objective_is_rejected() {
        // A report whose objective contradicts the model value must stay
        // rejected: omitting the constant cannot rescue it.
        let mut model = LpModel::new();
        let x = model.add_binary("x");
        model.set_objective(LinExpr::sum([(2.0, x)]));
        model.add_constraint("pick", LinExpr::sum([(1.0, x)]), Comparison::Eq, 1.0);
        let solution =
            parse_sol(1, "Optimal - objective value -2\n      0 x0 1 0\n").expect("parse");
        validate_solution(solution, &model)
            .expect_err("a wrong objective report must stay rejected");
    }

    fn solve(model: &LpModel, opts: &SolveOpts) -> LpSolution {
        match CbcSolver::new().solve(model, opts) {
            Ok(solution) => solution,
            Err(SolverError::Spawn { .. }) => missing_cbc(),
            Err(other) => panic!("cbc failed unexpectedly: {other}"),
        }
    }

    #[test]
    fn cbc_solves_a_known_milp_with_long_hierarchy_names() {
        // minimize -(3 x0 + 2 x1)  s.t.  x0 + x1 <= 4,  x0 + 3 x1 <= 6
        // binary optimum: x0 = x1 = 1, objective -5.
        let mut model = LpModel::new();
        // The same flattened path labels a column comment and a row.
        let path = "stage_0_".repeat(256);
        let x0 = model.add_binary(format!("x_{path}worker"));
        let x1 = model.add_binary("x1");
        model.set_objective(LinExpr::sum([(-3.0, x0), (-2.0, x1)]));
        model.add_constraint(
            format!("vertex_{path}worker"),
            LinExpr::sum([(1.0, x0), (1.0, x1)]),
            Comparison::Le,
            4.0,
        );
        model.add_constraint(
            "c1",
            LinExpr::sum([(1.0, x0), (3.0, x1)]),
            Comparison::Le,
            6.0,
        );

        let opts = SolveOpts {
            threads: Some(1),
            ..SolveOpts::default()
        };
        let sol = solve(&model, &opts);
        assert!(
            sol.is_found(),
            "a feasible MILP must solve; got {:?}",
            sol.status
        );
        for var in [x0, x1] {
            let value = sol.value(var).expect("reported column");
            assert!(approx(value, 1.0), "{var:?} = {value}");
        }
        assert!(approx(sol.objective, -5.0), "objective = {}", sol.objective);
    }

    #[test]
    fn cbc_returns_the_full_affine_objective() {
        let (mut model, x) = affine_model(2.0);
        model.add_constraint("pick", LinExpr::sum([(1.0, x)]), Comparison::Eq, 1.0);

        let solution = solve(&model, &SolveOpts::default());
        assert_eq!(solution.status, LpStatus::Optimal);
        assert!(approx(solution.objective, 3.0));
    }

    /// A placement with no edge prices nothing but the formulation's
    /// constant one, and must still read back as the model's own columns.
    #[test]
    fn cbc_solves_a_constant_only_objective() {
        let mut model = LpModel::new();
        let a = model.add_binary("a");
        let b = model.add_binary("b");
        model.set_objective(LinExpr::new().plus_constant(1.0));
        model.add_constraint(
            "pick",
            LinExpr::sum([(1.0, a), (1.0, b)]),
            Comparison::Eq,
            1.0,
        );

        let solution = solve(&model, &SolveOpts::default());
        assert_eq!(solution.status, LpStatus::Optimal);
        assert_eq!(solution.values.len(), 2);
        assert!(approx(solution.objective, 1.0));
    }

    #[test]
    fn cbc_reports_infeasible_model() {
        // x binary, x >= 1 and x <= 0 — no solution.
        let mut model = LpModel::new();
        let x = model.add_binary("x");
        model.add_constraint("lo", LinExpr::sum([(-1.0, x)]), Comparison::Le, -1.0);
        model.add_constraint("hi", LinExpr::sum([(1.0, x)]), Comparison::Le, 0.0);

        let sol = solve(&model, &SolveOpts::default());
        assert_eq!(sol.status, LpStatus::Infeasible, "must be infeasible");
    }
}
