//! The [`Solver`] abstraction: turn an [`LpModel`]
//! into an [`LpSolution`]. Backends (CBC first) implement it.

use std::collections::HashMap;
use std::time::Duration;

use crate::solver::model::{Comparison, LinExpr, LpModel, LpVar, VarKind};

/// Tolerance used when checking CBC's decimal solution-file output. The
/// formulations' one-of-k readback shares it, so a value accepted by
/// [`LpSolution::checked_objective`] also reads back as a valid selection.
pub(crate) const SOLUTION_TOLERANCE: f64 = 1e-6;

/// Decode the same binary decision for validation and readback.
pub(super) fn binary(value: f64) -> Option<bool> {
    if value.abs() <= SOLUTION_TOLERANCE {
        Some(false)
    } else if (value - 1.0).abs() <= SOLUTION_TOLERANCE {
        Some(true)
    } else {
        None
    }
}

/// The outcome status the solver reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LpStatus {
    /// The solver proved that the returned solution is optimal.
    Optimal,
    /// The solver stopped early with a feasible, integral incumbent.
    Feasible,
    /// The model has no feasible solution.
    Infeasible,
    /// The objective is unbounded.
    Unbounded,
    /// The solver stopped without a usable solution.
    NotSolved,
}

/// A solved model's status, objective, and variable assignment.
#[derive(Debug, Clone)]
pub struct LpSolution {
    pub status: LpStatus,
    pub objective: f64,
    /// Value of every model variable in a usable solution.
    pub values: HashMap<LpVar, f64>,
}

impl LpSolution {
    /// The value of `var`.
    ///
    /// Solver backends must return every model variable for a usable solution.
    /// Missing values are a malformed solver result, never an implicit zero.
    #[must_use]
    pub fn value(&self, var: LpVar) -> f64 {
        *self
            .values
            .get(&var)
            .unwrap_or_else(|| panic!("solver result omitted variable x{}", var.0))
    }

    /// Whether a usable solution was found.
    #[must_use]
    pub fn is_found(&self) -> bool {
        matches!(self.status, LpStatus::Optimal | LpStatus::Feasible)
    }

    /// Verify the incumbent and return the model cost of its assignment.
    /// Each backend checks its reported cost against this value.
    pub(crate) fn checked_objective(&mut self, model: &LpModel) -> Result<f64, SolverError> {
        let values = self.normalized_values(model)?;
        for constraint in &model.constraints {
            let (lhs, activity) = evaluate(&values, &constraint.expr)?;
            // A relative allowance on a hard budget would admit a whole
            // extra wire or resource on a sufficiently large design.
            let tolerance = if model.has_continuous(&constraint.expr) {
                scaled_tolerance([activity, constraint.rhs])
            } else {
                SOLUTION_TOLERANCE
            };
            let satisfied = match constraint.op {
                Comparison::Le => lhs <= constraint.rhs + tolerance,
                Comparison::Eq => (lhs - constraint.rhs).abs() <= tolerance,
            };
            if !satisfied {
                return Err(SolverError::InvalidSolution(format!(
                    "constraint `{}` is violated: {lhs} {:?} {}",
                    constraint.name, constraint.op, constraint.rhs,
                )));
            }
        }

        evaluate(&values, &model.objective).map(|(value, _)| value)
    }

    /// Verify and normalize each column once. Index the resulting values
    /// by model order for every constraint and objective term.
    fn normalized_values(&mut self, model: &LpModel) -> Result<Vec<f64>, SolverError> {
        if self.values.len() != model.vars.len() {
            return Err(SolverError::InvalidSolution(format!(
                "the incumbent contains {} values for a {}-variable model",
                self.values.len(),
                model.vars.len(),
            )));
        }

        let mut values = Vec::with_capacity(model.vars.len());
        for (index, definition) in model.vars.iter().enumerate() {
            let var = LpVar(u32::try_from(index).expect("variable count fits u32"));
            let value = self.values.get_mut(&var).ok_or_else(|| {
                SolverError::InvalidSolution(format!("the incumbent omitted variable x{index}"))
            })?;
            if !value.is_finite() {
                return Err(SolverError::InvalidSolution(format!(
                    "variable x{index} is not finite",
                )));
            }

            if definition.kind == VarKind::Binary {
                let selected = binary(*value).ok_or_else(|| {
                    SolverError::InvalidSolution(format!(
                        "binary variable x{index} has value {value}"
                    ))
                })?;
                *value = f64::from(selected);
            } else {
                let tolerance = scaled_tolerance([*value, definition.lower, definition.upper]);
                if *value < definition.lower - tolerance || *value > definition.upper + tolerance {
                    return Err(SolverError::InvalidSolution(format!(
                        "variable x{index} = {value} is outside [{}, {}]",
                        definition.lower, definition.upper,
                    )));
                }
            }
            values.push(*value);
        }
        Ok(values)
    }
}

// A small residual can come from cancellation of large terms. Accumulate
// absolute activity alongside the sum so each variable is read only once.
fn evaluate(values: &[f64], expression: &LinExpr) -> Result<(f64, f64), SolverError> {
    let mut value = expression.constant;
    let mut activity = value.abs();
    for (coefficient, var) in &expression.terms {
        let variable = values.get(var.0 as usize).ok_or_else(|| {
            SolverError::InvalidSolution(format!("the incumbent omitted variable x{}", var.0))
        })?;
        let term = coefficient * variable;
        value += term;
        activity += term.abs();
    }
    if !value.is_finite() || !activity.is_finite() {
        return Err(SolverError::InvalidSolution(
            "evaluating the incumbent produced a non-finite value".to_string(),
        ));
    }
    Ok((value, activity))
}

pub(super) fn scaled_tolerance(values: impl IntoIterator<Item = f64>) -> f64 {
    let scale = values
        .into_iter()
        .filter(|value| value.is_finite())
        .fold(1.0_f64, |scale, value| scale.max(value.abs()));
    SOLUTION_TOLERANCE * scale
}

/// Tunable limits handed to a [`Solver`].
#[derive(Debug, Clone, Default)]
pub struct SolveOpts {
    /// Wall-clock limit; the solver returns its best incumbent when it expires.
    pub time_limit: Option<Duration>,
    /// Solver parallelism. `Some(1)` selects serial execution.
    pub threads: Option<u32>,
    /// Absolute MIP optimality gap to accept.
    pub mip_gap_abs: Option<f64>,
}

impl SolveOpts {
    /// Reject options that CBC would otherwise reinterpret or silently ignore.
    pub fn validate(&self) -> Result<(), SolverError> {
        if self.time_limit.is_some_and(|limit| limit.is_zero()) {
            return Err(SolverError::InvalidOptions(
                "the solver time limit must be greater than zero".to_string(),
            ));
        }
        if self.threads == Some(0) {
            return Err(SolverError::InvalidOptions(
                "the solver thread count must be greater than zero".to_string(),
            ));
        }
        if self
            .mip_gap_abs
            .is_some_and(|gap| !gap.is_finite() || gap < 0.0)
        {
            return Err(SolverError::InvalidOptions(
                "the absolute MIP gap must be finite and non-negative".to_string(),
            ));
        }
        Ok(())
    }
}

/// Why a [`Solver`] run failed to produce a solution.
#[derive(Debug, thiserror::Error)]
pub enum SolverError {
    /// Solver options are outside the backend-independent valid domain.
    #[error("invalid solver options: {0}")]
    InvalidOptions(String),
    /// The solver binary could not be found or spawned.
    #[error("failed to run the solver `{program}`: {source}")]
    Spawn {
        /// The program that could not be launched.
        program: String,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// The solver ran but exited with a failure status.
    #[error("solver exited with status {status}: {stderr}")]
    ToolFailure {
        /// The process exit code, or -1 if terminated by a signal.
        status: i32,
        /// Captured standard error.
        stderr: String,
    },
    /// The solver's output could not be parsed.
    #[error("could not parse solver output: {0}")]
    BadOutput(String),
    /// The solver claimed an incumbent that does not satisfy the model.
    #[error("solver returned an invalid incumbent: {0}")]
    InvalidSolution(String),
    /// The model itself could not be rendered for the solver.
    #[error("invalid LP model: {0}")]
    InvalidModel(String),
}

/// A backend that solves an [`LpModel`].
pub trait Solver {
    /// Solve `model` under `opts`.
    ///
    /// Returns `Ok` with an [`LpSolution`] whenever the solver ran to
    /// completion — including [`LpStatus::Infeasible`], which is an answer,
    /// not an error. Invalid options, tool failures, malformed output, and an
    /// invalid claimed incumbent return `Err`.
    fn solve(&self, model: &LpModel, opts: &SolveOpts) -> Result<LpSolution, SolverError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binary_model() -> (LpModel, LpVar) {
        let mut model = LpModel::new();
        let x = model.add_binary("x");
        model.set_objective(LinExpr::sum([(1.0, x)]));
        model.add_constraint("pick", LinExpr::sum([(1.0, x)]), Comparison::Eq, 1.0);
        (model, x)
    }

    fn bound_model_with_reported_max(reported_max: f64) -> (LpModel, LpSolution) {
        let mut model = LpModel::new();
        let max_crossings = model.add_continuous("max_crossings", 0.0, f64::INFINITY);
        let path = model.add_binary("path");
        let demand = 1_498.0;
        let capacity = 5_277.0;
        model.set_objective(LinExpr::sum([(1.0, max_crossings)]));
        model.add_constraint(
            "bound",
            LinExpr::sum([(demand, path), (-capacity, max_crossings)]),
            Comparison::Le,
            0.0,
        );
        let incumbent = LpSolution {
            status: LpStatus::Optimal,
            objective: reported_max,
            values: HashMap::from([(max_crossings, reported_max), (path, 1.0)]),
        };
        (model, incumbent)
    }

    #[test]
    fn solve_options_reject_zero_limits_and_invalid_gaps() {
        let zero_time = SolveOpts {
            time_limit: Some(Duration::ZERO),
            ..SolveOpts::default()
        };
        assert!(matches!(
            zero_time.validate(),
            Err(SolverError::InvalidOptions(_))
        ));

        let zero_threads = SolveOpts {
            threads: Some(0),
            ..SolveOpts::default()
        };
        assert!(matches!(
            zero_threads.validate(),
            Err(SolverError::InvalidOptions(_))
        ));

        for gap in [f64::NAN, f64::INFINITY, -0.1] {
            let absolute = SolveOpts {
                mip_gap_abs: Some(gap),
                ..SolveOpts::default()
            };
            absolute.validate().expect_err("invalid absolute gap");
        }
    }

    #[test]
    fn incumbent_validation_fails_closed() {
        let (model, x) = binary_model();
        let mut missing = LpSolution {
            status: LpStatus::Optimal,
            objective: 0.0,
            values: HashMap::new(),
        };
        assert!(matches!(
            missing.checked_objective(&model),
            Err(SolverError::InvalidSolution(_))
        ));

        let mut fractional = LpSolution {
            status: LpStatus::Feasible,
            objective: 0.5,
            values: HashMap::from([(x, 0.5)]),
        };
        assert!(matches!(
            fractional.checked_objective(&model),
            Err(SolverError::InvalidSolution(_))
        ));

        let mut infeasible = LpSolution {
            status: LpStatus::Optimal,
            objective: 0.0,
            values: HashMap::from([(x, 0.0)]),
        };
        assert!(matches!(
            infeasible.checked_objective(&model),
            Err(SolverError::InvalidSolution(_))
        ));
    }

    #[test]
    fn incumbent_validation_accepts_verified_early_solution() {
        let (model, x) = binary_model();
        let mut incumbent = LpSolution {
            status: LpStatus::Feasible,
            objective: 1.0,
            values: HashMap::from([(x, 1.0)]),
        };
        incumbent
            .checked_objective(&model)
            .expect("valid incumbent");
        assert!(incumbent.is_found());
    }

    #[test]
    fn hard_budget_checks_the_selected_resources_even_at_large_scale() {
        let (mut model, x) = binary_model();
        // A continuous column with zero weight leaves this a hard budget.
        let flow = model.add_continuous("flow", 0.0, 1.0);
        model.add_constraint(
            "wires",
            LinExpr::sum([(2_000_001.0, x), (-0.0, flow)]),
            Comparison::Le,
            2_000_000.0,
        );
        for value in [1.0, 1.0 - 5e-7] {
            let mut solution = LpSolution {
                status: LpStatus::Feasible,
                objective: value,
                values: [(x, value), (flow, 0.0)].into(),
            };
            assert!(matches!(solution.checked_objective(&model),
                Err(SolverError::InvalidSolution(message)) if message.contains("wires")));
        }
    }

    #[test]
    fn incumbent_validation_accepts_scaled_constraint_rounding_residual() {
        let (model, mut incumbent) = bound_model_with_reported_max(0.283_873_41);
        let values = incumbent.normalized_values(&model).expect("variables");
        let (evaluated_residual, _) =
            evaluate(&values, &model.constraints[0].expr).expect("finite residual");
        assert!((evaluated_residual - 0.000_015_430_000_075_866_7).abs() < 1e-15);
        assert!(evaluated_residual > SOLUTION_TOLERANCE);
        incumbent
            .checked_objective(&model)
            .expect("scaled decimal-output residual is feasible");
    }

    #[test]
    fn incumbent_validation_rejects_material_scaled_constraint_violation() {
        let reported_max = (1_498.0 - 0.01) / 5_277.0;
        let (model, mut incumbent) = bound_model_with_reported_max(reported_max);
        assert!(matches!(
            incumbent.checked_objective(&model),
            Err(SolverError::InvalidSolution(_))
        ));
    }
}
