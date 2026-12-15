//! AST node types for Verilog code generation.
//!
//! These types support programmatic construction of Verilog fragments.
//! They are used by tapa-codegen to build new modules (FSM, crossbar)
//! and to generate code snippets appended to existing HLS modules.

use std::fmt;

// ── Expressions ──────────────────────────────────────────────────────

/// A typed expression for code generation (richer than token-level).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// Named identifier: `foo`, `ap_clk`.
    Ident(String),
    /// Integer literal: `0`, `32'd15`.
    Lit(String),
    /// Binary operation: `lhs op rhs`.
    BinOp {
        lhs: Box<Self>,
        op: BinOperator,
        rhs: Box<Self>,
    },
    /// Bit index: `base[index]`.
    Index { base: Box<Self>, index: Box<Self> },
    /// Bit range: `base[msb:lsb]`.
    Range {
        base: Box<Self>,
        msb: Box<Self>,
        lsb: Box<Self>,
    },
    /// Concatenation: `{exprs[0], exprs[1], ...}`.
    Concat(Vec<Self>),
    /// Unary not: `!expr`.
    Not(Box<Self>),
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOperator {
    Eq,
    Plus,
    And,
}

impl fmt::Display for BinOperator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Eq => "==",
            Self::Plus => "+",
            Self::And => "&&",
        };
        f.write_str(s)
    }
}

// ── Expression constructors ──────────────────────────────────────────

impl Expr {
    pub fn ident(name: impl Into<String>) -> Self {
        Self::Ident(name.into())
    }

    pub fn lit(val: impl Into<String>) -> Self {
        Self::Lit(val.into())
    }

    pub fn int(val: u64) -> Self {
        Self::Lit(val.to_string())
    }

    pub fn int_const(width: u32, val: u64) -> Self {
        Self::Lit(format!("{width}'d{val}"))
    }

    fn bin_op(lhs: Self, op: BinOperator, rhs: Self) -> Self {
        Self::BinOp {
            lhs: Box::new(lhs),
            op,
            rhs: Box::new(rhs),
        }
    }

    pub fn eq(lhs: Self, rhs: Self) -> Self {
        Self::bin_op(lhs, BinOperator::Eq, rhs)
    }

    pub fn plus(lhs: Self, rhs: Self) -> Self {
        Self::bin_op(lhs, BinOperator::Plus, rhs)
    }

    pub fn logical_and(lhs: Self, rhs: Self) -> Self {
        Self::bin_op(lhs, BinOperator::And, rhs)
    }

    /// The logical AND of `terms`; no terms yield the AND identity `1'b1`.
    pub fn all(terms: impl IntoIterator<Item = Self>) -> Self {
        // Reduce a LUT's worth of inputs at a time. Keep the tree shallow
        // for formatting, cloning and dropping controllers with many children.
        let mut terms = terms.into_iter().fuse();
        let mut groups = std::iter::from_fn(|| terms.by_ref().take(6).reduce(Self::logical_and));
        let first = groups.next().unwrap_or_else(|| Self::lit("1'b1"));
        let Some(second) = groups.next() else {
            return first;
        };
        let mut level = vec![first, second];
        level.extend(groups);
        Self::all(level)
    }

    pub fn logical_not(inner: Self) -> Self {
        Self::Not(Box::new(inner))
    }

    pub fn index(base: Self, idx: Self) -> Self {
        Self::Index {
            base: Box::new(base),
            index: Box::new(idx),
        }
    }

    pub fn range(base: Self, msb: Self, lsb: Self) -> Self {
        Self::Range {
            base: Box::new(base),
            msb: Box::new(msb),
            lsb: Box::new(lsb),
        }
    }

    pub fn concat(exprs: Vec<Self>) -> Self {
        Self::Concat(exprs)
    }
}

// ── Port/Instance arguments ──────────────────────────────────────────

/// Named port connection: `.port_name(signal_expr)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortArg {
    pub port_name: String,
    pub connection: Expr,
}

impl PortArg {
    /// Connect an entire named signal.
    pub fn signal(port_name: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(port_name, Expr::ident(name))
    }

    pub fn new(port_name: impl Into<String>, connection: Expr) -> Self {
        Self {
            port_name: port_name.into(),
            connection,
        }
    }
}

/// Named parameter connection: `.param_name(value)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamArg {
    pub param_name: String,
    pub value: Expr,
}

impl ParamArg {
    /// Pass an unsized, nonnegative integer parameter.
    pub fn int(param_name: impl Into<String>, value: impl Into<u64>) -> Self {
        Self::new(param_name, Expr::int(value.into()))
    }

    pub fn new(param_name: impl Into<String>, value: Expr) -> Self {
        Self {
            param_name: param_name.into(),
            value,
        }
    }
}

// ── Module instantiation ─────────────────────────────────────────────

/// A module instantiation: `module_name #(...) instance_name (...);`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInstance {
    pub module_name: String,
    pub instance_name: String,
    pub params: Vec<ParamArg>,
    pub ports: Vec<PortArg>,
}

impl ModuleInstance {
    pub fn new(module_name: impl Into<String>, instance_name: impl Into<String>) -> Self {
        Self {
            module_name: module_name.into(),
            instance_name: instance_name.into(),
            params: Vec::new(),
            ports: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_params(mut self, params: Vec<ParamArg>) -> Self {
        self.params = params;
        self
    }

    #[must_use]
    pub fn with_ports(mut self, ports: Vec<PortArg>) -> Self {
        self.ports = ports;
        self
    }
}

// ── Continuous assignment ────────────────────────────────────────────

/// `assign lhs = rhs;`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousAssign {
    pub lhs: Expr,
    pub rhs: Expr,
}

impl ContinuousAssign {
    pub fn new(lhs: Expr, rhs: Expr) -> Self {
        Self { lhs, rhs }
    }
}

// ── Procedural blocks ────────────────────────────────────────────────

/// A statement inside a procedural block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    /// `lhs <= rhs;`
    NonblockingAssign { lhs: Expr, rhs: Expr },
    /// `if (cond) begin ... end [else begin ... end]`
    If {
        cond: Expr,
        then_body: Vec<Self>,
        else_body: Vec<Self>,
    },
    /// `case (expr) ... endcase`
    Case {
        expr: Expr,
        items: Vec<CaseItem>,
        default: Vec<Self>,
    },
}

/// A single case item: `value: begin ... end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseItem {
    pub value: Expr,
    pub body: Vec<Statement>,
}

impl CaseItem {
    pub fn new(value: Expr, body: Vec<Statement>) -> Self {
        Self { value, body }
    }
}

/// `always @(posedge clk) begin ... end`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlwaysBlock {
    pub clk: String,
    pub body: Vec<Statement>,
}

impl AlwaysBlock {
    pub fn posedge(clk: impl Into<String>, body: Vec<Statement>) -> Self {
        Self {
            clk: clk.into(),
            body,
        }
    }
}
