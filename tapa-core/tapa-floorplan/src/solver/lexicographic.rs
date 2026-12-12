//! Break ties in placement and routing by minimizing the sum of candidate
//! indices at the achieved primary cost. Coupled choices can still tie.

use crate::solver::solve::SOLUTION_TOLERANCE;
use crate::solver::{
    Comparison, LinExpr, LpModel, LpSolution, LpVar, SolveOpts, Solver, SolverError, VarKind,
};

/// Row name pinning the achieved primary objective.
const PIN_ROW: &str = "lexicographic_pin";

/// The routing utilization variable is printed as a rounded decimal. Let
/// its exact value satisfy the pin. The binary objectives are evaluated
/// from the choices themselves. Relative slack there can buy extra hops
/// or distance on large designs.
fn pin_bound(lp: &LpModel, achieved: f64) -> f64 {
    if lp
        .objective
        .terms
        .iter()
        .any(|(_, var)| lp.vars[var.0 as usize].kind == VarKind::Continuous)
    {
        SOLUTION_TOLERANCE.mul_add(achieved.abs().max(1.0), achieved)
    } else {
        achieved
    }
}

/// Move the current objective into the pin row. Retain the primary
/// incumbent if the second solve ends without a usable solution.
pub fn refine(
    lp: &mut LpModel,
    solver: &dyn Solver,
    opts: &SolveOpts,
    primary: LpSolution,
    rank_rows: &[Vec<LpVar>],
) -> Result<LpSolution, SolverError> {
    let bound = pin_bound(lp, primary.objective);
    let pinned = std::mem::replace(&mut lp.objective, rank_objective(rank_rows));
    lp.add_constraint(PIN_ROW, pinned, Comparison::Le, bound);
    let refined = solver.solve(lp, opts)?;
    if refined.is_found() {
        Ok(refined)
    } else {
        log::warn!("lexicographic refinement found no incumbent, keeping the primary solution");
        Ok(primary)
    }
}

/// The stable candidate ranking `Σ candidate_index·var` over the one-of-k
/// rows; the zero-ranked candidate of every row is free.
fn rank_objective(rank_rows: &[Vec<LpVar>]) -> LinExpr {
    let mut terms = LinExpr::new();
    for row in rank_rows {
        for (index, &var) in row.iter().enumerate() {
            let rank = u32::try_from(index).expect("candidate count fits u32");
            if rank > 0 {
                terms.push(f64::from(rank), var);
            }
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::assign::add_one_of_k_row;
    use crate::solver::LpStatus;

    /// Return a scripted result without invoking an external solver.
    struct ScriptedSolver {
        solution: LpSolution,
    }

    impl Solver for ScriptedSolver {
        fn solve(&self, model: &LpModel, _opts: &SolveOpts) -> Result<LpSolution, SolverError> {
            let mut solution = self.solution.clone();
            if solution.is_found() {
                solution.values = model
                    .vars
                    .iter()
                    .enumerate()
                    .map(|(index, _)| (LpVar(u32::try_from(index).expect("index fits u32")), 0.0))
                    .collect();
                solution.objective = 0.0;
            }
            Ok(solution)
        }
    }

    fn tiny_model() -> (LpModel, Vec<Vec<LpVar>>) {
        let mut model = LpModel::new();
        let first = add_one_of_k_row(&mut model, "first", 2, |i| format!("a_{i}"));
        let second = add_one_of_k_row(&mut model, "second", 3, |i| format!("b_{i}"));
        model.set_objective(LinExpr::sum([(1.0, first[0])]));
        (model, vec![first, second])
    }

    #[test]
    fn rank_is_the_candidate_index_with_rank_zero_free() {
        let (_, rows) = tiny_model();
        let objective = rank_objective(&rows);
        assert_eq!(
            objective.terms,
            vec![(1.0, rows[0][1]), (1.0, rows[1][1]), (2.0, rows[1][2]),],
            "candidate 0 of each row is free, later candidates pay their index",
        );
    }

    #[test]
    fn refine_pins_first_then_replaces_the_objective() {
        let (mut model, rows) = tiny_model();
        // Relative tolerance at a million would make the preferred, more
        // expensive candidate feasible for the rank solve.
        let cost = LinExpr::sum([(1_000_001.0, rows[0][0]), (1_000_000.0, rows[0][1])]);
        model.set_objective(cost.clone());
        let rows_before = model.num_constraints();
        let solver = ScriptedSolver {
            solution: LpSolution {
                status: LpStatus::Optimal,
                objective: 0.0,
                values: std::collections::HashMap::new(),
            },
        };

        let primary = LpSolution {
            objective: 1_000_000.0,
            ..solver.solution.clone()
        };
        let refined = refine(&mut model, &solver, &SolveOpts::default(), primary, &rows)
            .expect("scripted solve succeeds");
        assert_eq!(refined.objective.to_bits(), 0.0_f64.to_bits());
        assert_eq!(model.num_constraints(), rows_before + 1);
        let pin_row = &model.constraints[rows_before];
        assert_eq!(pin_row.name, PIN_ROW);
        assert_eq!(pin_row.op, Comparison::Le);
        assert_eq!(pin_row.expr, cost);
        assert_eq!(pin_row.rhs.to_bits(), 1_000_000.0_f64.to_bits());
        assert_eq!(model.objective, rank_objective(&rows));
    }

    /// A continuous objective comes back from the solver as rounded decimals.
    /// Pinning that value exactly can exclude the very incumbent it came from,
    /// which silently costs the refinement — and the reproducibility it buys.
    #[test]
    fn the_pin_admits_the_incumbent_it_was_read_from() {
        // The routing balance objective: 1498 wires over a 5277-wire budget,
        // as CBC prints it.
        let mut lp = LpModel::new();
        let max = lp.add_continuous("max_crossings", 0.0, f64::INFINITY);
        lp.set_objective(LinExpr::sum([(1.0, max)]));
        let exact = 1498.0 / 5277.0;
        let printed = 0.283_873_41;
        assert!(printed < exact, "the printed value rounds down");
        assert!(
            pin_bound(&lp, printed) >= exact,
            "the pin must still admit the exact incumbent",
        );
        // The slack stays far below anything that could change the answer.
        assert!(pin_bound(&lp, printed) - printed < 1e-6);
        assert!(
            pin_bound(&lp, 0.0) > 0.0,
            "a zero objective still admits itself"
        );
    }

    #[test]
    fn refine_keeps_the_primary_when_the_refinement_finds_nothing() {
        let (mut model, rows) = tiny_model();
        let solver = ScriptedSolver {
            solution: LpSolution {
                status: LpStatus::Infeasible,
                objective: 0.0,
                values: std::collections::HashMap::new(),
            },
        };
        let primary = LpSolution {
            status: LpStatus::Feasible,
            objective: 1.0,
            values: [(rows[0][0], 1.0)].into(),
        };
        let refined = refine(&mut model, &solver, &SolveOpts::default(), primary, &rows)
            .expect("scripted solve succeeds");
        assert_eq!(refined.status, LpStatus::Feasible);
        assert_eq!(refined.value(rows[0][0]).to_bits(), 1.0_f64.to_bits());
    }
}
