//! One-of-k binary assignment rows, shared by the placement and routing
//! formulations.
//!
//! Each vertex chooses one region, each edge one pair of endpoints and
//! each net one path. All three use a binary variable per candidate.
//! [`ChoiceRow`] identifies the contiguous variables for one decision.

use crate::solver::solve::binary;
use crate::solver::{Comparison, LinExpr, LpModel, LpSolution, LpVar};

/// The model keeps the terms. Retain only the range of variable indices.
#[derive(Clone, Copy)]
pub struct ChoiceRow(std::range::Range<usize>);

impl ChoiceRow {
    /// Add one binary variable per candidate in order and require one selection.
    pub fn add(
        lp: &mut LpModel,
        name: impl Into<String>,
        labels: impl IntoIterator<Item = impl std::fmt::Display>,
    ) -> Self {
        let start = lp.num_vars();
        let row = LinExpr::sum(labels.into_iter().map(|label| (1.0, lp.add_column(label))));
        lp.add_constraint(name, row, Comparison::Eq, 1.0);
        Self((start..lp.num_vars()).into())
    }

    pub fn vars(self) -> impl ExactSizeIterator<Item = LpVar> {
        self.0.into_iter().map(LpVar::at)
    }

    #[cfg(test)]
    pub fn var(self, position: usize) -> LpVar {
        self.vars()
            .nth(position)
            .expect("candidate in this choice row")
    }

    /// Rank zero contributes no term to either symmetry or tie-breaking.
    pub fn rank_terms(self) -> impl Iterator<Item = (f64, LpVar)> {
        self.vars().enumerate().skip(1).map(|(index, var)| {
            let rank = u32::try_from(index).expect("candidate index fits u32");
            (f64::from(rank), var)
        })
    }

    /// Validate the binary variables in order, requiring exactly one selection.
    pub fn read(self, solution: &LpSolution) -> Result<usize, OneOfKError> {
        let mut selected = 0;
        let mut chosen = 0;
        for (position, var) in self.vars().enumerate() {
            let &value = solution
                .values
                .get(&var)
                .ok_or(OneOfKError::MissingVariable(var, position))?;
            if binary(value).ok_or(OneOfKError::NonBinary(var, position, value))? {
                chosen = position;
                selected += 1;
            }
        }
        if selected == 1 {
            Ok(chosen)
        } else {
            Err(OneOfKError::SelectionCount { selected })
        }
    }
}

/// The caller identifies the vertex or net. Report the solver column and
/// candidate index together so a malformed answer can be checked against the LP.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum OneOfKError {
    #[error("solver omitted x{column} (candidate {1})", column = .0.0)]
    MissingVariable(LpVar, usize),
    #[error("variable x{column} (candidate {1}) is not binary ({2})", column = .0.0)]
    NonBinary(LpVar, usize, f64),
    #[error("selected {selected} candidates instead of exactly one")]
    SelectionCount { selected: usize },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::{fixtures, LpStatus, VarKind};

    #[test]
    fn one_of_k_row_shape() {
        let mut model = LpModel::new();
        let row = ChoiceRow::add(&mut model, "chooser", ["c_0", "c_1", "c_2"]);
        assert_eq!(row.vars().len(), 3);
        assert_eq!(model.num_vars(), 3);
        assert_eq!(model.num_constraints(), 1);

        let text = crate::solver::write_cplex_lp(&model).expect("render");
        assert!(text.contains("chooser: 1 x0 + 1 x1 + 1 x2 = 1"), "{text}");
        for (kind, ..) in model.domains() {
            assert_eq!(kind, VarKind::Binary);
        }
    }

    #[test]
    fn read_one_of_k_requires_one_binary_selection() {
        use OneOfKError::{MissingVariable, NonBinary, SelectionCount};

        let mut model = LpModel::new();
        let row = ChoiceRow::add(&mut model, "chooser", ["c_0", "c_1", "c_2"]);
        let solution =
            |values: [f64; 3]| fixtures::solution(LpStatus::Optimal, 0.0, row.vars().zip(values));
        assert_eq!(row.read(&solution([1e-9, 1.0 - 1e-9, 0.0])), Ok(1));
        for (position, var) in row.vars().enumerate() {
            let mut invalid = solution([0.0, 1.0, 0.0]);
            invalid.values.remove(&var);
            assert_eq!(row.read(&invalid), Err(MissingVariable(var, position)));
            let value = 0.5;
            invalid.values.insert(var, value);
            assert_eq!(row.read(&invalid), Err(NonBinary(var, position, value)));
        }
        for (values, selected) in [([0.0; 3], 0), ([1.0, 1.0, 0.0], 2), ([1.0; 3], 3)] {
            assert_eq!(
                row.read(&solution(values)),
                Err(SelectionCount { selected })
            );
        }
    }
}
