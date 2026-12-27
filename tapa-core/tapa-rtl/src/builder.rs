//! Verilog expressions and declarations for code generation.
//!
//! These types support programmatic construction of Verilog fragments.
//! The code generator uses them to build FSM modules and add logic
//! such as crossbar instances to existing HLS modules.

// ── Expressions ──────────────────────────────────────────────────────

/// Source of a generated expression. Equality compares the emitted Verilog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr(String);

impl Expr {
    pub fn ident(name: impl Into<String>) -> Self {
        let mut name = name.into();
        name.push_str(crate::emit::ident_end(&name));
        Self(name)
    }

    /// Insert a literal or verbatim source fragment.
    pub fn lit(val: impl Into<String>) -> Self {
        Self(val.into())
    }

    pub fn int(val: u64) -> Self {
        Self(val.to_string())
    }

    pub fn int_const(width: u32, val: u64) -> Self {
        Self(format!("{width}'d{val}"))
    }

    fn binary(Self(lhs): Self, op: &str, Self(rhs): Self) -> Self {
        Self(["(", &lhs, op, &rhs, ")"].concat())
    }

    pub fn eq(lhs: Self, rhs: Self) -> Self {
        Self::binary(lhs, " == ", rhs)
    }

    pub fn plus(lhs: Self, rhs: Self) -> Self {
        Self::binary(lhs, " + ", rhs)
    }

    pub fn logical_and(lhs: Self, rhs: Self) -> Self {
        Self::binary(lhs, " && ", rhs)
    }

    /// The logical AND of `terms`; no terms yield the AND identity `1'b1`.
    pub fn all(terms: impl IntoIterator<Item = Self>) -> Self {
        // Group six inputs at a time. Write the balanced expression into
        // one buffer even for controllers with thousands of children.
        fn join(out: &mut String, terms: &[Expr]) {
            if let [term] = terms {
                out.push_str(&term.0);
                return;
            }
            let mut group = 1;
            while group * 6 < terms.len() {
                group *= 6;
            }
            let (first, rest) = terms.split_at(group);
            let groups = rest.chunks(group);
            out.extend(std::iter::repeat_n('(', groups.len()));
            join(out, first);
            for next in groups {
                out.push_str(" && ");
                join(out, next);
                out.push(')');
            }
        }

        let mut terms: Vec<_> = terms.into_iter().collect();
        if terms.len() < 2 {
            return terms.pop().unwrap_or_else(|| Self::lit("1'b1"));
        }
        let bytes = terms.iter().map(|e| e.0.len()).sum::<usize>();
        let mut out = String::with_capacity(bytes + (terms.len() - 1) * "( && )".len());
        join(&mut out, &terms);
        Self(out)
    }

    pub fn logical_not(Self(inner): Self) -> Self {
        Self(["!", &inner].concat())
    }

    pub fn index(Self(base): Self, Self(idx): Self) -> Self {
        Self([base.as_str(), "[", &idx, "]"].concat())
    }

    pub fn range(Self(base): Self, Self(msb): Self, Self(lsb): Self) -> Self {
        Self([base.as_str(), "[", &msb, ":", &lsb, "]"].concat())
    }

    pub fn concat(exprs: Vec<Self>) -> Self {
        let mut source = String::with_capacity(exprs.iter().map(|e| e.0.len() + 2).sum());
        source.push('{');
        for (i, part) in exprs.into_iter().enumerate() {
            if i != 0 {
                source.push_str(", ");
            }
            source.push_str(&part.0);
        }
        source.push('}');
        Self(source)
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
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
