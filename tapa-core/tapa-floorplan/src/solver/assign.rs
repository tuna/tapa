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
        labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let start = lp.num_vars();
        let row = LinExpr::sum(labels.into_iter().map(|label| (1.0, lp.add_binary(label))));
        lp.add_constraint(name, row, Comparison::Eq, 1.0);
        Self((start..lp.num_vars()).into())
    }

    pub fn vars(self) -> impl ExactSizeIterator<Item = LpVar> {
        self.0.into_iter().map(LpVar::at)
    }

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
                .ok_or(OneOfKError::MissingVariable { position })?;
            if binary(value).ok_or(OneOfKError::NonBinary { position, value })? {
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

/// The formulations give selection errors their own context and wording.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum OneOfKError {
    #[error("solver result omitted the one-of-k variable at position {position}")]
    MissingVariable { position: usize },
    #[error("one-of-k variable at position {position} is not binary: {value}")]
    NonBinary { position: usize, value: f64 },
    #[error("one-of-k row selected {selected} choices instead of exactly one")]
    SelectionCount { selected: usize },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::{LpStatus, VarKind};

    #[test]
    fn one_of_k_row_shape() {
        let mut model = LpModel::new();
        let row = ChoiceRow::add(&mut model, "chooser", ["c_0", "c_1", "c_2"]);
        assert_eq!(row.vars().len(), 3);
        assert_eq!(model.num_vars(), 3);
        assert_eq!(model.num_constraints(), 1);

        let text = crate::solver::write_cplex_lp(&model).expect("render");
        assert!(text.contains("chooser: 1 x0 + 1 x1 + 1 x2 = 1"), "{text}");
        for var in &model.vars {
            assert_eq!(var.kind, VarKind::Binary);
        }
    }

    fn solution(row: ChoiceRow, values: &[f64]) -> LpSolution {
        LpSolution {
            status: LpStatus::Optimal,
            objective: 0.0,
            values: row.vars().zip(values.iter().copied()).collect(),
        }
    }

    #[test]
    fn read_one_of_k_accepts_a_tolerant_single_selection() {
        let mut model = LpModel::new();
        let row = ChoiceRow::add(&mut model, "chooser", ["c_0", "c_1", "c_2"]);
        let solution = solution(row, &[1e-9, 1.0 - 1e-9, 0.0]);
        assert_eq!(
            row.read(&solution),
            Ok(1),
            "solver-rounded binary values read back as the single selected choice"
        );
    }

    #[test]
    fn read_one_of_k_rejects_malformed_selections() {
        let mut model = LpModel::new();
        let row = ChoiceRow::add(&mut model, "chooser", ["c_0", "c_1", "c_2"]);

        let mut missing = solution(row, &[0.0, 1.0, 0.0]);
        missing.values.remove(&row.var(0));
        assert!(matches!(
            row.read(&missing),
            Err(OneOfKError::MissingVariable { position: 0 })
        ));

        let fractional = solution(row, &[0.5, 1.0, 0.0]);
        assert!(matches!(
            row.read(&fractional),
            Err(OneOfKError::NonBinary { position: 0, .. })
        ));

        let none = solution(row, &[0.0, 0.0, 0.0]);
        assert!(matches!(
            row.read(&none),
            Err(OneOfKError::SelectionCount { selected: 0 })
        ));

        let two = solution(row, &[1.0, 1.0, 0.0]);
        assert!(matches!(
            row.read(&two),
            Err(OneOfKError::SelectionCount { selected: 2 })
        ));
    }
}
