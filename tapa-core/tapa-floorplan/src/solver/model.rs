//! A small mixed-integer linear-program model: variables, a linear objective,
//! and linear constraints. Portable across ILP tools — [`crate::solver`]
//! writes it to CPLEX-LP text and a backend solves it.

use std::collections::HashMap;

/// A handle to a variable in an [`LpModel`]; its `u32` is the variable's
/// index, which is also its LP name `x{index}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LpVar(pub u32);

impl LpVar {
    pub(super) fn at(index: usize) -> Self {
        Self(u32::try_from(index).expect("variable count fits u32"))
    }
}

/// The domain of a variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    /// `{0, 1}`.
    Binary,
    /// Real within its bounds.
    Continuous,
}

/// A constraint's comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// `≤`
    Le,
    /// `=`
    Eq,
}

impl Comparison {
    /// The CPLEX-LP operator text.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Le => "<=",
            Self::Eq => "=",
        }
    }
}

/// A linear expression: `Σ coef·var + constant`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinExpr {
    /// The `(coefficient, variable)` terms, in insertion order.
    pub terms: Vec<(f64, LpVar)>,
    /// The constant offset.
    pub constant: f64,
}

impl LinExpr {
    /// An empty expression (value `0`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an expression from `(coefficient, variable)` terms.
    #[must_use]
    pub fn sum(terms: impl IntoIterator<Item = (f64, LpVar)>) -> Self {
        Self {
            terms: terms.into_iter().collect(),
            constant: 0.0,
        }
    }

    /// CBC accepts each variable once per row. Sum in insertion order,
    /// keeping the first position. Strictly increasing IDs relative to
    /// the first need no index, even when a coupling row ends with the
    /// earlier assignment variable.
    fn combined(mut self) -> Self {
        let start = self.terms.first().map_or(0, |(_, var)| var.0);
        let offsets = self.terms.iter().map(|(_, var)| var.0.wrapping_sub(start));
        if offsets.is_sorted_by(|a, b| a < b) {
            return self;
        }
        let mut positions = HashMap::with_capacity(self.terms.len());
        for i in 0..self.terms.len() {
            let (coefficient, var) = self.terms[i];
            let next = positions.len();
            let slot = *positions.entry(var).or_insert(next);
            if slot == next {
                self.terms[next] = (coefficient, var);
            } else {
                self.terms[slot].0 += coefficient;
            }
        }
        self.terms.truncate(positions.len());
        self
    }

    /// The terms CBC sees. A zero coefficient, including negative zero,
    /// contributes neither to the row nor to its rounding tolerance.
    pub(super) fn nonzero_terms(&self) -> impl Iterator<Item = (f64, LpVar)> + '_ {
        self.terms.iter().copied().filter(|&(coef, _)| coef != 0.0)
    }

    /// Append generated coefficients in model order, skipping zero loads.
    /// Expressions built from arbitrary terms may still contain zeros after
    /// repeated coefficients have been summed.
    pub(crate) fn push(&mut self, coefficient: f64, var: LpVar) {
        if coefficient != 0.0 {
            self.terms.push((coefficient, var));
        }
    }

    /// Set the constant offset.
    #[must_use]
    pub fn plus_constant(mut self, constant: f64) -> Self {
        self.constant = constant;
        self
    }
}

/// Internal variable record.
#[derive(Debug, Clone)]
pub(crate) struct VarDef {
    /// Optional human-readable label, emitted as an LP comment for debugging.
    pub label: String,
    pub kind: VarKind,
    pub lower: f64,
    pub upper: f64,
}

/// Internal constraint record.
#[derive(Debug, Clone)]
pub(crate) struct ConstraintDef {
    pub name: String,
    pub expr: LinExpr,
    pub op: Comparison,
    pub rhs: f64,
}

/// A mixed-integer linear program: variables, an objective, and constraints.
/// The formulations always minimize.
///
/// Variables are added with [`LpModel::add_binary`] / [`LpModel::add_continuous`],
/// which return an [`LpVar`] handle. The objective is a [`LinExpr`]; constraints
/// are `expr op rhs`.
#[derive(Debug, Clone, Default)]
pub struct LpModel {
    pub(crate) objective: LinExpr,
    pub(crate) vars: Vec<VarDef>,
    pub(crate) constraints: Vec<ConstraintDef>,
}

impl LpModel {
    /// A fresh minimization model with an empty objective.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn add_var(
        &mut self,
        label: impl Into<String>,
        kind: VarKind,
        lower: f64,
        upper: f64,
    ) -> LpVar {
        let var = LpVar::at(self.vars.len());
        self.vars.push(VarDef {
            label: label.into(),
            kind,
            lower,
            upper,
        });
        var
    }

    /// Add a `{0, 1}` variable.
    pub fn add_binary(&mut self, label: impl Into<String>) -> LpVar {
        self.add_var(label, VarKind::Binary, 0.0, 1.0)
    }

    /// Add a continuous variable bounded by `[lower, upper]` (use
    /// [`f64::INFINITY`] for an open upper bound).
    pub fn add_continuous(&mut self, label: impl Into<String>, lower: f64, upper: f64) -> LpVar {
        self.add_var(label, VarKind::Continuous, lower, upper)
    }

    /// Only continuous columns can introduce decimal output residuals
    /// after the binary choices have been read back.
    pub(crate) fn has_continuous(&self, expr: &LinExpr) -> bool {
        expr.nonzero_terms()
            .any(|(_, var)| self.vars[var.0 as usize].kind == VarKind::Continuous)
    }

    /// Replace the objective expression.
    pub fn set_objective(&mut self, objective: LinExpr) {
        self.objective = objective.combined();
    }

    /// Add a named constraint `expr op rhs`.
    pub fn add_constraint(
        &mut self,
        name: impl Into<String>,
        expr: LinExpr,
        op: Comparison,
        rhs: f64,
    ) {
        self.constraints.push(ConstraintDef {
            name: name.into(),
            expr: expr.combined(),
            op,
            rhs,
        });
    }

    /// The number of variables.
    #[must_use]
    pub fn num_vars(&self) -> usize {
        self.vars.len()
    }

    /// The number of constraints.
    #[must_use]
    pub fn num_constraints(&self) -> usize {
        self.constraints.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insertion_order_is_preserved() {
        let mut model = LpModel::new();
        let a = model.add_binary("a");
        let b = model.add_binary("b");
        let c = model.add_binary("c");

        let mut row = LinExpr::new();
        row.push(2.0, c);
        row.push(-1.0, a);
        row.push(3.0, b);
        assert_eq!(row.terms, vec![(2.0, c), (-1.0, a), (3.0, b)]);
        assert_eq!(
            row.constant.to_bits(),
            0.0_f64.to_bits(),
            "a collected row carries no constant offset",
        );
    }

    #[test]
    fn a_cloned_row_extends_independently() {
        let mut model = LpModel::new();
        let a = model.add_binary("a");
        let b = model.add_binary("b");
        let cap = model.add_continuous("cap", 0.0, f64::INFINITY);

        let mut crossings = LinExpr::new();
        crossings.push(4.0, a);
        crossings.push(4.0, b);
        let hard_row = crossings.clone();
        let mut normalization = crossings;
        normalization.push(-8.0, cap);

        assert_eq!(hard_row.terms, vec![(4.0, a), (4.0, b)]);
        assert_eq!(normalization.terms, vec![(4.0, a), (4.0, b), (-8.0, cap)]);
    }
}
