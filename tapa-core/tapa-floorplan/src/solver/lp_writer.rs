//! Rendering an [`LpModel`] to CPLEX-LP text — the format CBC reads.
//!
//! Variables are emitted by index as `x{index}`, which is LP-safe and unique
//! by construction; each variable's human label rides along as a `\` comment.
//! Binary variables go in the `Binaries` section; only non-default bounds are
//! written.

use std::fmt::Write as _;

use crate::solver::model::{Comparison, LinExpr, LpModel, VarKind};
use crate::solver::SolverError;

// CoinLpIO limits ordinary row names to 100 characters. Keep comment
// fragments within the same bound so long paths never form one token.
const LABEL_LIMIT: usize = 100;

impl LpModel {
    /// CBC and model recording must report the same rendering errors.
    pub(super) fn solver_input(&self) -> Result<String, SolverError> {
        write_cplex_lp(self).map_err(|error| SolverError::InvalidModel(error.to_string()))
    }
}

/// Why a model could not be rendered as CPLEX-LP text.
#[derive(Debug, thiserror::Error)]
pub enum LpWriteError {
    /// A constraint with no variable terms is unsatisfiable; rendering it
    /// would change the model's semantics (CBC aborts on such lines, so the
    /// only rewritable form is the dropped — wrong — model).
    #[error("constraint `{name}` reduces to the unsatisfiable constant `0 {op:?} {rhs}`")]
    UnsatisfiableConstant {
        /// Constraint label from the model.
        name: String,
        /// Its comparison operator.
        op: Comparison,
        /// Right-hand side after folding the expression constant.
        rhs: f64,
    },
}

/// Render `model` as CPLEX-LP text, terminated by a trailing newline.
///
/// Constant-only constraints that are vacuously true (e.g. a cut with no
/// crossing edges: `0 <= capacity`) are dropped, since CBC aborts on them;
/// unsatisfiable ones are a hard error rather than a silent model change.
pub fn write_cplex_lp(model: &LpModel) -> Result<String, LpWriteError> {
    let mut out = String::new();
    for (index, var) in model.vars.iter().enumerate() {
        write_comment(&mut out, format_args!("x{index}"), &var.label);
    }

    out.push_str("Minimize\n obj: ");
    let constant = model.objective.constant;
    if !write_terms(&mut out, &model.objective) {
        // CBC interprets '0 + 1' as an extra variable. A constant objective
        // must stand alone.
        let _ = write!(out, "{constant}");
    } else if constant > 0.0 {
        let _ = write!(out, " + {constant}");
    } else if constant < 0.0 {
        let _ = write!(out, " - {}", -constant);
    }

    out.push_str("\nSubject To\n");
    for (index, row) in model.constraints.iter().enumerate() {
        let rhs = row.rhs - row.expr.constant;
        let start = out.len();
        write_label(&mut out, index, &row.name);
        if write_terms(&mut out, &row.expr) {
            let _ = writeln!(out, " {} {rhs}", row.op.as_str());
        } else if empty_constraint_is_vacuous(row.op, rhs) {
            out.truncate(start);
        } else {
            return Err(LpWriteError::UnsatisfiableConstant {
                name: row.name.clone(),
                op: row.op,
                rhs,
            });
        }
    }

    // Omit empty sections and the implicit [0, +∞) continuous domain.
    for (kind, mut heading) in [
        (VarKind::Continuous, "Bounds\n"),
        (VarKind::Binary, "Binaries\n"),
    ] {
        for (index, var) in model
            .vars
            .iter()
            .enumerate()
            .filter(|(_, v)| v.kind == kind)
        {
            let (lower, upper) = (var.lower, var.upper);
            if kind == VarKind::Continuous && !(upper.is_finite() || lower.abs() > 0.0) {
                continue;
            }
            out.push_str(std::mem::take(&mut heading));
            let _ = match kind {
                VarKind::Binary => writeln!(out, " x{index}"),
                VarKind::Continuous if upper.is_finite() => {
                    writeln!(out, " {lower} <= x{index} <= {upper}")
                }
                VarKind::Continuous => writeln!(out, " x{index} >= {lower}"),
            };
        }
    }
    out.push_str("End\n");
    Ok(out)
}

/// Append nonzero terms in model order. Both objectives and constraints
/// need to know whether the expression was constant.
fn write_terms(out: &mut String, expr: &LinExpr) -> bool {
    let start = out.len();
    for (coef, var) in expr.nonzero_terms() {
        if out.len() != start {
            out.push_str(if coef < 0.0 { " - " } else { " + " });
        } else if coef < 0.0 {
            out.push_str("- ");
        }
        let _ = write!(out, "{} x{}", coef.abs(), var.0);
    }
    out.len() != start
}

/// Whether a constant-only constraint '0 op rhs' holds.
fn empty_constraint_is_vacuous(op: Comparison, rhs: f64) -> bool {
    match op {
        Comparison::Le => rhs >= 0.0,
        Comparison::Eq => rhs.abs() < f64::EPSILON,
    }
}

fn write_comment(out: &mut String, id: std::fmt::Arguments<'_>, label: &str) {
    for mut text in label.split(['\r', '\n', '\0']) {
        while !text.is_empty() {
            let (part, rest) = text.split_at(text.floor_char_boundary(LABEL_LIMIT));
            let _ = writeln!(out, "\\ {id}: {part}");
            text = rest;
        }
    }
}

/// Keep row labels LP-safe and out of the solution parser's x[0-9]+ namespace.
fn write_label(out: &mut String, index: usize, name: &str) {
    let prefix = name.chars().next().is_none_or(|c| c.is_ascii_digit())
        || (name.starts_with('x')
            && name.len() > 1
            && name[1..].bytes().all(|c| c.is_ascii_digit()));
    if name.chars().count() + usize::from(prefix) > LABEL_LIMIT {
        // The dot distinguishes these rows from every sanitized name.
        write_comment(out, format_args!("r.{index}"), name);
        let _ = write!(out, " r.{index}: ");
        return;
    }
    out.push(' ');
    if prefix {
        out.push('c');
    }
    out.extend(
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }),
    );
    out.push_str(": ");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::model::{Comparison, LinExpr, LpModel};

    #[test]
    fn golden_lp_text() {
        let mut model = LpModel::new();
        let pick = model.add_binary("pick");
        let count = model.add_continuous("count", 0.0, 5.0);
        let flow = model.add_continuous("flow_amt", 0.0, f64::INFINITY);

        model.set_objective(
            LinExpr::sum([(2.0, pick), (-3.0, count), (1.0, flow)]).plus_constant(1.0),
        );
        model.add_constraint(
            "cap",
            LinExpr::sum([(1.0, pick), (2.0, count)]),
            Comparison::Le,
            5.0,
        );
        model.add_constraint(
            "flow",
            LinExpr::sum([(1.0, count), (-1.0, flow)]),
            Comparison::Eq,
            0.0,
        );
        // A constraint whose expression carries a constant, to pin RHS folding.
        model.add_constraint(
            "off",
            LinExpr::sum([(1.0, pick)]).plus_constant(1.0),
            Comparison::Le,
            2.0,
        );

        let expected = "\
\\ x0: pick
\\ x1: count
\\ x2: flow_amt
Minimize
 obj: 2 x0 - 3 x1 + 1 x2 + 1
Subject To
 cap: 1 x0 + 2 x1 <= 5
 flow: 1 x1 - 1 x2 = 0
 off: 1 x0 <= 1
Bounds
 0 <= x1 <= 5
Binaries
 x0
End
";
        assert_eq!(write_cplex_lp(&model).expect("render"), expected);
    }

    #[test]
    fn constraint_names_never_enter_the_variable_namespace() {
        let mut model = LpModel::new();
        let v = model.add_binary("");
        for name in ["x0", "x42", "x_0", "x"] {
            model.add_constraint(name, LinExpr::sum([(1.0, v)]), Comparison::Le, 1.0);
        }
        let text = write_cplex_lp(&model).expect("render");
        assert!(text.contains("cx0:"), "x0 must be prefixed, got:\n{text}");
        assert!(text.contains("cx42:"), "x42 must be prefixed, got:\n{text}");
        assert!(text.contains("x_0:"), "x_0 is safe as-is, got:\n{text}");
        assert!(
            text.contains(" x0"),
            "the variable keeps its namespace, got:\n{text}"
        );
    }

    #[test]
    fn constraint_names_are_sanitized() {
        let mut model = LpModel::new();
        let v = model.add_binary("");
        model.add_constraint(
            "cut_x=3_capacity",
            LinExpr::sum([(1.0, v)]),
            Comparison::Le,
            1.0,
        );
        assert!(
            write_cplex_lp(&model)
                .expect("render")
                .contains("cut_x_3_capacity:"),
            "the `=` must be sanitized to `_`",
        );
    }

    #[test]
    fn vacuous_constant_constraints_are_dropped() {
        let mut model = LpModel::new();
        let v = model.add_binary("v");
        model.set_objective(LinExpr::sum([(1.0, v)]));
        // `0 <= 5` and `0 <= 0` hold regardless of any assignment.
        model.add_constraint("vacuous_le", LinExpr::sum([(0.0, v)]), Comparison::Le, 5.0);
        model.add_constraint("vacuous_eq", LinExpr::default(), Comparison::Eq, 0.0);
        let text = write_cplex_lp(&model).expect("vacuous rows are dropped");
        assert!(!text.contains("vacuous"), "got:\n{text}");
    }

    #[test]
    fn unsatisfiable_constant_constraints_are_an_error() {
        let mut model = LpModel::new();
        let v = model.add_binary("v");
        model.set_objective(LinExpr::sum([(1.0, v)]));
        model.add_constraint("impossible", LinExpr::sum([(0.0, v)]), Comparison::Le, -1.0);
        let err = write_cplex_lp(&model).expect_err("0 <= -1 cannot be rendered");
        assert!(
            matches!(err, LpWriteError::UnsatisfiableConstant { .. }),
            "got {err}"
        );

        let solver = crate::solver::CbcSolver::new();
        let recorder = crate::solver::fingerprint::RecordingSolver::new(&solver, Some("partition"));
        assert!(matches!(
            crate::solver::Solver::solve(&recorder, &model, &crate::solver::SolveOpts::default()),
            Err(SolverError::InvalidModel(_))
        ));
        assert_eq!(recorder.calls(), 1);
        assert!(recorder.into_records().is_empty());

        let mut model = LpModel::new();
        model.add_constraint("bad_eq", LinExpr::default(), Comparison::Eq, 0.5);
        assert!(
            write_cplex_lp(&model).is_err(),
            "a nonzero constant equality is unsatisfiable"
        );
    }
}
