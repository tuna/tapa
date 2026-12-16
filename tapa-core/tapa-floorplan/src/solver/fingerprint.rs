//! Deterministic fingerprints of the exact [`LpModel`]s the formulations
//! hand to a solver, so refactor commits can prove solver-input identity
//! without re-recording anything.
//!
//! Every solve call is fingerprinted twice:
//!
//! * the **structure** fingerprint — per-variable domains in model order,
//!   the canonical objective, and the canonical row multiset. Canonical
//!   forms sum duplicate coefficients per variable, drop zero
//!   coefficients, and sort, so reordered-equivalent or
//!   aggregate-identical models fingerprint *equal* while any real change
//!   (a coefficient, a bound, a right-hand side, an operator, a row, the
//!   objective) differs; and
//! * the **exact LP text** digest — the CPLEX-LP rendering CBC actually
//!   parses, order-sensitive, the strictest possible gate short of the
//!   solution itself.
//!
//! Each record also captures the solve outcome (status and achieved
//! objective), so an outcome drift shows even when the model did not
//! change. Hashes are FNV-1a 64 over unambiguous canonical strings; with a
//! handful of models per design, pairwise collision odds are astronomically
//! below the structural differences this gate hunts for.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;

use super::model::{LinExpr, LpModel, VarKind};
use super::solve::{LpSolution, LpStatus, SolveOpts, Solver, SolverError};

/// FNV-1a 64: dependency-free, deterministic across platforms and runs.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Feed bytes into a running FNV-1a 64 state.
fn fnv1a64(state: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(state, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Render a hash state in its stable `.json` form.
fn hex64(hash: u64) -> String {
    format!("0x{hash:016x}")
}

/// The fingerprints from one `solve` call: the model as handed over, plus
/// how that solve answered.
#[derive(Debug, Clone)]
pub struct SolveFingerprint {
    /// 0-based sequence number within the phase's recording.
    pub index: usize,
    /// Number of variables.
    pub vars: usize,
    /// Number of constraint rows (as built, before the writer drops any
    /// vacuous constant rows).
    pub constraints: usize,
    /// Nonzero coefficients across the canonical objective plus rows.
    pub nonzeros: usize,
    /// FNV hash of every variable's `(kind, lower, upper)` in model order.
    pub var_domains: String,
    /// FNV hash of the canonical objective (order-independent).
    pub objective: String,
    /// FNV hash of the canonical, sorted row strings (order-independent).
    pub rows: String,
    /// FNV hash of the exact rendered CPLEX-LP text (order-sensitive).
    pub exact_lp_text: String,
    /// The solve outcome on this model.
    pub solve_status: &'static str,
    /// The achieved objective the solver reported.
    pub solve_objective: f64,
}

impl SolveFingerprint {
    /// Fingerprint the model; the outcome fields are filled post-solve.
    fn of_model(model: &LpModel, index: usize) -> Result<Self, SolverError> {
        let exact_lp_text = hex64(fnv1a64(FNV_OFFSET, model.solver_input()?.as_bytes()));
        let mut nonzeros = 0;
        let mut terms = Vec::new();
        let mut append_terms = |text: &mut String, expr: &LinExpr| {
            terms.clear();
            terms.extend(expr.nonzero_terms());
            terms.sort_unstable_by_key(|&(_, var)| var);
            nonzeros += terms.len();
            for &(coefficient, var) in &terms {
                let _ = write!(text, "{:016x}@x{};", coefficient.to_bits(), var.0);
            }
        };
        let mut text = String::new();
        append_terms(&mut text, &model.objective);
        let _ = write!(text, "C{:016x}", model.objective.constant.to_bits());
        let objective = hex64(fnv1a64(FNV_OFFSET, text.as_bytes()));

        // Canonical rows fold the constant into the RHS. Sort their
        // ranges in one buffer and hash each row including its delimiter.
        text.clear();
        let mut rows = Vec::with_capacity(model.constraints.len());
        for row in &model.constraints {
            let start = text.len();
            let rhs = row.rhs - row.expr.constant;
            let _ = write!(text, "{}{:016x}|", row.op.as_str(), rhs.to_bits());
            append_terms(&mut text, &row.expr);
            text.push('\0');
            rows.push(start..text.len());
        }
        rows.sort_unstable_by_key(|range| &text[range.clone()]);
        let hash = rows.into_iter().fold(FNV_OFFSET, |state, row| {
            fnv1a64(state, &text.as_bytes()[row])
        });
        Ok(Self {
            index,
            vars: model.vars.len(),
            constraints: model.constraints.len(),
            nonzeros,
            var_domains: var_domains_hash(model),
            objective,
            rows: hex64(hash),
            exact_lp_text,
            solve_status: "unrecorded",
            solve_objective: f64::NAN,
        })
    }
}

fn status_str(status: LpStatus) -> &'static str {
    match status {
        LpStatus::Optimal => "optimal",
        LpStatus::Feasible => "feasible",
        LpStatus::Infeasible => "infeasible",
        LpStatus::Unbounded => "unbounded",
        LpStatus::NotSolved => "not_solved",
    }
}

/// The variable-domain hash: `(kind, lower, upper)` per variable, in model
/// order (order-sensitive on purpose: variable order is solution identity).
fn var_domains_hash(model: &LpModel) -> String {
    let mut state = FNV_OFFSET;
    for var in &model.vars {
        let kind = match var.kind {
            VarKind::Binary => "bin",
            VarKind::Continuous => "con",
        };
        state = fnv1a64(state, kind.as_bytes());
        state = fnv1a64(state, &var.lower.to_bits().to_be_bytes());
        state = fnv1a64(state, &var.upper.to_bits().to_be_bytes());
    }
    hex64(state)
}

/// Count every solve in a phase, with full model fingerprints on request.
pub struct RecordingSolver<'a> {
    inner: &'a dyn Solver,
    calls: Cell<usize>,
    solved: Option<RefCell<Vec<SolveFingerprint>>>,
}

impl<'a> RecordingSolver<'a> {
    pub fn counting(inner: &'a dyn Solver) -> Self {
        Self {
            inner,
            calls: Cell::new(0),
            solved: None,
        }
    }

    pub fn recording(inner: &'a dyn Solver) -> Self {
        Self {
            solved: Some(RefCell::default()),
            ..Self::counting(inner)
        }
    }

    /// An invocation counts even if the model or the solver fails.
    pub fn calls(&self) -> usize {
        self.calls.get()
    }

    pub fn into_records(self) -> Vec<SolveFingerprint> {
        self.solved.unwrap_or_default().into_inner()
    }
}

impl Solver for RecordingSolver<'_> {
    fn solve(&self, model: &LpModel, opts: &SolveOpts) -> Result<LpSolution, SolverError> {
        self.calls.set(self.calls.get() + 1);
        let Some(solved) = &self.solved else {
            return self.inner.solve(model, opts);
        };
        let mut fingerprint = SolveFingerprint::of_model(model, solved.borrow().len())?;
        let solution = self.inner.solve(model, opts)?;
        fingerprint.solve_status = status_str(solution.status);
        fingerprint.solve_objective = solution.objective;
        solved.borrow_mut().push(fingerprint);
        Ok(solution)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::model::{Comparison, LpVar};

    fn fingerprint(model: &LpModel) -> SolveFingerprint {
        SolveFingerprint::of_model(model, 0).expect("valid LP")
    }

    fn two_row_model() -> LpModel {
        let mut model = LpModel::new();
        let a = model.add_binary("a");
        let b = model.add_binary("b");
        model.set_objective(LinExpr::sum([(1.0, a), (2.0, b)]).plus_constant(1.0));
        model.add_constraint(
            "row_a",
            LinExpr::sum([(1.0, a), (3.0, b)]),
            Comparison::Le,
            4.0,
        );
        model.add_constraint("row_b", LinExpr::sum([(2.0, a)]), Comparison::Le, 1.0);
        model
    }

    #[test]
    fn term_reordering_fingerprints_equal() {
        let model = two_row_model();

        let mut reordered = LpModel::new();
        let a = reordered.add_binary("a");
        let b = reordered.add_binary("b");
        // Same rows with terms inserted in the other order.
        reordered.set_objective(LinExpr::sum([(2.0, b), (1.0, a)]).plus_constant(1.0));
        reordered.add_constraint("row_b", LinExpr::sum([(2.0, a)]), Comparison::Le, 1.0);
        reordered.add_constraint(
            "row_a",
            LinExpr::sum([(3.0, b), (1.0, a)]),
            Comparison::Le,
            4.0,
        );

        let first = fingerprint(&model);
        let second = fingerprint(&reordered);
        assert_eq!(first.objective, second.objective, "canonical objective");
        assert_eq!(first.rows, second.rows, "canonical rows");
        assert_eq!(first.nonzeros, second.nonzeros);
        assert_eq!(first.var_domains, second.var_domains);
        assert_ne!(
            first.exact_lp_text, second.exact_lp_text,
            "the exact LP text remains order-sensitive by design",
        );
    }

    #[test]
    fn duplicate_terms_combine_before_solving_and_hashing() {
        let mut base = LpModel::new();
        let x = base.add_binary("x");
        let y = base.add_binary("y");
        let render = |objective, row| {
            let mut model = base.clone();
            model.set_objective(objective);
            model.add_constraint("row", row, Comparison::Le, 1.0);
            fingerprint(&model)
        };
        let combined = render(LinExpr::sum([(2.0, y)]), LinExpr::sum([(5.0, y), (1.0, x)]));
        let split = render(
            LinExpr::sum([(1.0, x), (2.0, y), (-1.0, x)]),
            LinExpr::sum([(2.0, y), (1.0, x), (3.0, y)]),
        );
        assert_eq!(combined.rows, split.rows);
        assert_eq!(combined.objective, split.objective);
        assert_eq!(combined.exact_lp_text, split.exact_lp_text);
    }

    #[test]
    fn real_changes_show() {
        let baseline = fingerprint(&two_row_model());

        let mut changed = two_row_model();
        changed.constraints[1].rhs = 2.0;
        assert_ne!(
            baseline.rows,
            fingerprint(&changed).rows,
            "a right-hand-side change must show",
        );

        let mut changed = two_row_model();
        let mut objective = changed.objective.clone();
        objective.push(3.0, LpVar(0));
        changed.set_objective(objective);
        let drifted = fingerprint(&changed);
        assert_ne!(baseline.objective, drifted.objective, "objective terms");
        assert_eq!(
            baseline.nonzeros, drifted.nonzeros,
            "duplicate objective terms combine, so the nonzero count holds",
        );

        let mut changed = two_row_model();
        changed.constraints[1].expr.terms.push((3.0, LpVar(1)));
        let drifted = fingerprint(&changed);
        assert_ne!(
            baseline.nonzeros, drifted.nonzeros,
            "a genuinely new term changes the nonzero count",
        );
        assert_ne!(baseline.rows, drifted.rows);

        let mut changed = two_row_model();
        changed.vars[1].kind = VarKind::Continuous;
        assert_ne!(
            baseline.var_domains,
            fingerprint(&changed).var_domains,
            "a variable-domain change must show",
        );
    }
}
