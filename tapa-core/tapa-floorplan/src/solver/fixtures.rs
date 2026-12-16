//! Scripted solver responses for testing model readback and validation.

use super::{LpModel, LpSolution, LpStatus, LpVar, SolveOpts, Solver, SolverError};

/// Explicit columns let tests represent missing and malformed incumbents.
pub fn solution(
    status: LpStatus,
    objective: f64,
    values: impl IntoIterator<Item = (LpVar, f64)>,
) -> LpSolution {
    LpSolution {
        status,
        objective,
        values: values.into_iter().collect(),
    }
}

pub fn uniform(model: &LpModel, value: f64) -> LpSolution {
    let columns = (0..model.num_vars()).map(|i| (LpVar::at(i), value));
    solution(LpStatus::Optimal, 0.0, columns)
}

/// Empty and all-zero assignments exercise distinct solver contracts.
pub enum Answer {
    Never,
    Empty(LpStatus),
    Uniform(f64),
    Select(LpVar, f64),
}

impl Solver for Answer {
    fn solve(&self, model: &LpModel, _: &SolveOpts) -> Result<LpSolution, SolverError> {
        Ok(match *self {
            Self::Never => panic!("invalid routing input must be rejected before solving"),
            Self::Empty(status) => solution(status, 0.0, []),
            Self::Uniform(value) => uniform(model, value),
            Self::Select(var, objective) => {
                let mut response = uniform(model, 0.0);
                response.objective = objective;
                response.values.insert(var, 1.0);
                response
            }
        })
    }
}
