//! Deterministic fingerprints of the exact [`LpModel`]s the formulations
//! hand to a solver, so refactor commits can prove solver-input identity
//! without re-recording anything.
//!
//! Every recorded solve has two fingerprints:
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
use std::fmt::{LowerHex, Write as _};

use serde::{Serialize, Serializer};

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
fn hex64<S: Serializer>(hash: impl LowerHex, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("0x{hash:016x}"))
}

/// A completed solve, numbered among recorded models of its phase.
#[derive(Serialize)]
pub struct SolveFingerprint {
    index: usize,
    phase: &'static str,
    #[serde(flatten)]
    model: ModelFingerprint,
    solve_status: &'static str,
    solve_objective: f64,
}

/// Compute the whole model fingerprint before calling the underlying solver.
#[derive(Serialize)]
struct ModelFingerprint {
    /// Number of variables.
    vars: usize,
    /// Number of constraint rows (as built, before the writer drops any
    /// vacuous constant rows).
    constraints: usize,
    /// Nonzero coefficients across the canonical objective plus rows.
    nonzeros: usize,
    /// FNV hash of every variable's `(kind, lower, upper)` in model order.
    #[serde(serialize_with = "hex64")]
    var_domains: u64,
    /// FNV hash of the canonical objective (order-independent).
    #[serde(serialize_with = "hex64")]
    objective: u64,
    /// FNV hash of the canonical, sorted row strings (order-independent).
    #[serde(serialize_with = "hex64")]
    rows: u64,
    /// FNV hash of the exact rendered CPLEX-LP text (order-sensitive).
    #[serde(serialize_with = "hex64")]
    exact_lp_text: u64,
}

impl ModelFingerprint {
    fn of_model(model: &LpModel) -> Result<Self, SolverError> {
        let exact_lp_text = fnv1a64(FNV_OFFSET, model.solver_input()?.as_bytes());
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
        let objective = fnv1a64(FNV_OFFSET, text.as_bytes());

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
            vars: model.num_vars(),
            constraints: model.constraints.len(),
            nonzeros,
            var_domains: var_domains_hash(model),
            objective,
            rows: hash,
            exact_lp_text,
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
fn var_domains_hash(model: &LpModel) -> u64 {
    let mut state = FNV_OFFSET;
    for (kind, lower, upper) in model.domains() {
        let kind = match kind {
            VarKind::Binary => "bin",
            VarKind::Continuous => "con",
        };
        state = fnv1a64(state, kind.as_bytes());
        state = fnv1a64(state, &lower.to_bits().to_be_bytes());
        state = fnv1a64(state, &upper.to_bits().to_be_bytes());
    }
    state
}

/// Count every solve in a phase, with full model fingerprints on request.
pub struct RecordingSolver<'a> {
    inner: &'a dyn Solver,
    calls: Cell<usize>,
    phase: Option<&'static str>,
    solved: RefCell<Vec<SolveFingerprint>>,
}

impl<'a> RecordingSolver<'a> {
    /// A named phase records complete solves. An unnamed phase only counts calls.
    pub fn new(inner: &'a dyn Solver, phase: Option<&'static str>) -> Self {
        Self {
            inner,
            calls: Cell::new(0),
            phase,
            solved: RefCell::default(),
        }
    }

    /// An invocation counts even if the model or the solver fails.
    pub fn calls(&self) -> usize {
        self.calls.get()
    }

    pub fn into_records(self) -> Vec<SolveFingerprint> {
        self.solved.into_inner()
    }
}

impl Solver for RecordingSolver<'_> {
    fn solve(&self, model: &LpModel, opts: &SolveOpts) -> Result<LpSolution, SolverError> {
        self.calls.set(self.calls.get() + 1);
        let Some(phase) = self.phase else {
            return self.inner.solve(model, opts);
        };
        let index = self.solved.borrow().len();
        let fingerprint = ModelFingerprint::of_model(model)?;
        let solution = self.inner.solve(model, opts)?;
        self.solved.borrow_mut().push(SolveFingerprint {
            index,
            phase,
            model: fingerprint,
            solve_status: status_str(solution.status),
            solve_objective: solution.objective,
        });
        Ok(solution)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::model::{Comparison, LpVar};

    fn fingerprint(model: &LpModel) -> ModelFingerprint {
        ModelFingerprint::of_model(model).expect("valid LP")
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
        changed.bounds.push((LpVar(1), 0.0, 1.0));
        assert_ne!(
            baseline.var_domains,
            fingerprint(&changed).var_domains,
            "a variable-domain change must show",
        );
    }
}
