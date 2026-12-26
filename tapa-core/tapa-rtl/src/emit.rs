//! Verilog text emission (Display implementations) for all AST types.

use std::collections::HashMap;
use std::fmt;

use crate::builder::{
    AlwaysBlock, BinOperator, ContinuousAssign, Expr, ModuleInstance, ParamArg, PortArg, Statement,
};
use crate::expression::Expression;
use crate::module::{identifier, SignalSyntax};
use crate::param::Parameter;
use crate::port::{Direction, Port, Width};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

// Declaration keywords are read and written with the same spelling.
// Operators appear only in generated expressions.
macro_rules! tokens {
    ($kind:ident { $($variant:ident => $text:literal),+ }) => {
        impl fmt::Display for $kind {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self { $(Self::$variant => $text),+ })
            }
        }
    };
    (keywords $kind:ident { $($variant:ident => $text:literal),+ }) => {
        tokens!($kind { $($variant => $text),+ });
        impl $kind {
            pub(crate) fn from_keyword(word: &str) -> Option<Self> {
                match word { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

tokens!(keywords Direction { Input => "input", Output => "output", Inout => "inout" });
tokens!(keywords SignalKind { Wire => "wire", Reg => "reg" });
tokens!(BinOperator { Eq => "==", Plus => "+", And => "&&" });

// ── Helpers ──────────────────────────────────────────────────────────

/// An identifier as Verilog source. An escaped identifier (`\a[0]`) runs to
/// the next whitespace, so it carries its terminating space; without it a
/// following `,`, `;`, `(` or `[` would join the name.
pub fn ident(name: &str) -> impl fmt::Display + '_ {
    let end = if name.starts_with('\\') { " " } else { "" };
    fmt::from_fn(move |f| write!(f, "{name}{end}"))
}

/// Render range bounds and parameter defaults directly into their container.
pub fn expression(tokens: &Expression) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        tokens
            .iter()
            .try_for_each(|token| write!(f, "{}", ident(token)))
    })
}

/// One argument per line, comma-separated (the last line carries no comma).
fn write_arg_lines(
    f: &mut fmt::Formatter<'_>,
    args: impl ExactSizeIterator<Item = impl fmt::Display>,
) -> fmt::Result {
    let count = args.len();
    for (i, arg) in args.enumerate() {
        let comma = if i + 1 < count { "," } else { "" };
        writeln!(f, "  {arg}{comma}")?;
    }
    Ok(())
}

/// Comma-separated module ports, with one indented declaration per line.
pub fn port_declarations(ports: &[Port]) -> impl fmt::Display + '_ {
    fmt::from_fn(|f| write_arg_lines(f, ports.iter()))
}

fn write_statements(f: &mut fmt::Formatter<'_>, stmts: &[Statement], indent: usize) -> fmt::Result {
    let pad = fmt::from_fn(|f| write!(f, "{:indent$}", ""));
    for stmt in stmts {
        match stmt {
            Statement::NonblockingAssign { lhs, rhs } => writeln!(f, "{pad}{lhs} <= {rhs};")?,
            Statement::If {
                cond,
                then_body,
                else_body,
            } => {
                writeln!(f, "{pad}if ({cond}) begin")?;
                write_statements(f, then_body, indent + 2)?;
                if !else_body.is_empty() {
                    writeln!(f, "{pad}end else begin")?;
                    write_statements(f, else_body, indent + 2)?;
                }
                writeln!(f, "{pad}end")?;
            }
            Statement::Case {
                expr,
                items,
                default,
            } => {
                writeln!(f, "{pad}case ({expr})")?;
                let mut branch = |value: &dyn fmt::Display, body: &[Statement]| {
                    writeln!(f, "{pad}  {value}: begin")?;
                    write_statements(f, body, indent + 4)?;
                    writeln!(f, "{pad}  end")
                };
                for item in items {
                    branch(&item.value, &item.body)?;
                }
                if !default.is_empty() {
                    branch(&"default", default)?;
                }
                writeln!(f, "{pad}endcase")?;
            }
        }
    }
    Ok(())
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ident(name) => write!(f, "{}", ident(name)),
            Self::Lit(val) => f.write_str(val),
            Self::BinOp { lhs, op, rhs } => write!(f, "({lhs} {op} {rhs})"),
            Self::Index { base, index } => write!(f, "{base}[{index}]"),
            Self::Range { base, msb, lsb } => write!(f, "{base}[{msb}:{lsb}]"),
            Self::Concat(exprs) => {
                f.write_str("{")?;
                for (i, e) in exprs.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{e}")?;
                }
                f.write_str("}")
            }
            Self::Not(inner) => write!(f, "!{inner}"),
        }
    }
}

impl fmt::Display for Width {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}:{}]", expression(&self.msb), expression(&self.lsb))
    }
}

fn write_net(
    f: &mut fmt::Formatter<'_>,
    kind: Option<SignalKind>,
    width: Option<&Width>,
    name: &str,
    original: Option<(&str, &SignalSyntax)>,
) -> fmt::Result {
    let (prefix, gap, suffix) = original
        .filter(|(_, raw)| raw.kind.is_none() || raw.kind == kind)
        .map(|(src, raw)| {
            (
                &src[raw.prefix.clone()],
                &src[raw.after_width.clone()],
                &src[raw.suffix.clone()],
            )
        })
        .unwrap_or_default();
    if !prefix.is_empty() {
        f.write_str(prefix)?;
    } else if let Some(kind) = kind {
        write!(f, "{kind}")?;
    }
    if let Some(w) = width {
        write!(f, " {w}")?;
    }
    f.write_str(gap)?;
    if !gap.ends_with(char::is_whitespace) {
        f.write_str(" ")?;
    }
    write!(f, "{}{suffix}", ident(name))
}

fn port_declaration<'a>(
    port: &'a Port,
    kind: Option<SignalKind>,
    original: Option<(&'a str, &'a SignalSyntax)>,
) -> impl fmt::Display + 'a {
    fmt::from_fn(move |f| {
        write!(f, "{}", port.direction)?;
        if kind.is_some() || original.is_some_and(|(_, raw)| !raw.prefix.is_empty()) {
            f.write_str(" ")?;
        }
        write_net(f, kind, port.width.as_ref(), &port.name, original)
    })
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        port_declaration(self, Some(SignalKind::Wire), None).fmt(f)
    }
}

impl Signal {
    fn write(
        &self,
        f: &mut fmt::Formatter<'_>,
        original: Option<(&str, &SignalSyntax)>,
    ) -> fmt::Result {
        if let Some(attribute) = &self.attribute {
            write!(f, "(* {attribute} *) ")?;
        }
        let width = self.width.as_ref();
        write_net(f, Some(self.kind), width, &self.name, original)?;
        f.write_str(";")
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, None)
    }
}

impl fmt::Display for PortArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ".{}({})", ident(&self.port_name), self.connection)
    }
}

impl fmt::Display for ParamArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ".{}({})", ident(&self.param_name), self.value)
    }
}

/// Both module declarations and instances take parameters before their
/// ports. Vivado requires this order to resolve symbolic port widths.
fn write_signature(
    f: &mut fmt::Formatter<'_>,
    params: impl ExactSizeIterator<Item = impl fmt::Display>,
    instance: Option<&str>,
    ports: impl ExactSizeIterator<Item = impl fmt::Display>,
) -> fmt::Result {
    if params.len() != 0 {
        writeln!(f, " #(")?;
        write_arg_lines(f, params)?;
        f.write_str(")")?;
    }
    if let Some(name) = instance {
        let escape = if crate::parser::requires_instance_escape(name) {
            "\\"
        } else {
            ""
        };
        write!(f, " {escape}{name}")?;
    }
    writeln!(f, " (")?;
    write_arg_lines(f, ports)?;
    writeln!(f, ");")
}

impl ModuleInstance {
    pub(crate) fn named<'a>(&'a self, name: &'a str) -> impl fmt::Display + 'a {
        fmt::from_fn(move |f| {
            f.write_str(&self.module_name)?;
            write_signature(f, self.params.iter(), Some(name), self.ports.iter())
        })
    }
}

impl fmt::Display for ModuleInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.named(&self.instance_name).fmt(f)
    }
}

fn parameter(param: &Parameter) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        f.write_str("parameter")?;
        if let Some(w) = &param.width {
            write!(f, " {w}")?;
        }
        if param.default.is_empty() {
            write!(f, " {}", ident(&param.name))
        } else {
            write!(f, " {} = {}", param.name, expression(&param.default))
        }
    })
}

/// Fold plain storage into the port list. If preserving a separate
/// declaration requires its original position, keep the names in the
/// header and emit the port and storage declarations in the body.
pub fn declarations(module: &VerilogModule, preserve: bool) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        let mut storage = HashMap::new();
        if !module.signals.is_empty() || (preserve && !module.signal_syntax.is_empty()) {
            storage.extend(module.ports.iter().map(|p| (identifier(&p.name), None)));
            for signal in &module.signals {
                if let Some(kind) = storage.get_mut(identifier(&signal.name)) {
                    *kind = Some(signal.kind);
                }
            }
        }
        storage.retain(|&name, kind| {
            kind.is_some() || (preserve && matches!(module.signal_syntax.get(name), Some(None)))
        });
        // Storage with its own initializer or qualifiers must stay in
        // declaration order. It can refer to signals outside the header.
        let body_ports = preserve
            && storage.keys().any(|&name| {
                module.signal_syntax.contains_key(name)
                    || module
                        .port_syntax
                        .get(name)
                        .is_some_and(|s| s.kind.is_none())
            });
        let source = preserve.then_some(module.source());
        let ports = module.ports.iter().map(|port| {
            let name = identifier(&port.name);
            let separate = storage.get(name).copied();
            let raw = module.port_syntax.get(name);
            if body_ports && separate.is_some() {
                return port_declaration(port, None, source.zip(raw));
            }
            let raw = raw.filter(|_| separate.is_none());
            let kind = match port.direction {
                Direction::Output => separate.flatten().or_else(|| raw.and_then(|s| s.kind)),
                Direction::Input | Direction::Inout => None,
            }
            .unwrap_or(SignalKind::Wire);
            port_declaration(port, Some(kind), source.zip(raw))
        });
        let prefix = match module.original.declaration.start {
            0 => "module ",
            start => &module.source()[..start],
        };
        write!(f, "{prefix}{}", module.name)?;
        let params = module.parameters.iter().map(parameter);
        if body_ports {
            write_signature(f, params, None, module.ports.iter().map(|p| ident(&p.name)))?;
            for port in ports {
                writeln!(f, "{port};")?;
            }
        } else {
            write_signature(f, params, None, ports)?;
        }
        writeln!(f)?;
        for signal in &module.signals {
            let name = identifier(&signal.name);
            if body_ports || !storage.contains_key(name) {
                let raw =
                    source.and_then(|src| Some((src, module.signal_syntax.get(name)?.as_ref()?)));
                signal.write(f, raw)?;
                writeln!(f)?;
            }
        }
        writeln!(f)
    })
}

impl fmt::Display for ContinuousAssign {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "assign {} = {};", self.lhs, self.rhs)
    }
}

impl fmt::Display for AlwaysBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "always @(posedge {}) begin", ident(&self.clk))?;
        write_statements(f, &self.body, 2)?;
        writeln!(f, "end")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::CaseItem;

    #[test]
    fn expr_ident() {
        assert_eq!(Expr::ident("foo").to_string(), "foo");
    }

    #[test]
    fn expr_int_const() {
        assert_eq!(Expr::int_const(32, 15).to_string(), "32'd15");
    }

    #[test]
    fn expr_binop() {
        let e = Expr::eq(Expr::ident("state"), Expr::int_const(2, 0));
        assert_eq!(e.to_string(), "(state == 2'd0)");
    }

    #[test]
    fn a_wide_join_keeps_every_completion_in_order() {
        let names = (0..4097).map(|i| format!("done_{i}"));
        let join = Expr::all(names.clone().map(Expr::ident));
        let rtl = join.to_string();
        assert!(rtl
            .split(" && ")
            .map(|s| s.trim_matches(['(', ')']))
            .eq(names));
    }

    #[test]
    fn expr_concat() {
        let e = Expr::concat(vec![Expr::ident("a"), Expr::ident("b")]);
        assert_eq!(e.to_string(), "{a, b}");
    }

    #[test]
    fn expr_index() {
        let e = Expr::index(Expr::ident("data"), Expr::int(3));
        assert_eq!(e.to_string(), "data[3]");
    }

    #[test]
    fn expr_not() {
        assert_eq!(Expr::logical_not(Expr::ident("x")).to_string(), "!x");
    }

    #[test]
    fn width_display() {
        let w = Width {
            msb: vec!["31".to_owned()],
            lsb: vec!["0".to_owned()],
        };
        assert_eq!(w.to_string(), "[31:0]");
    }

    #[test]
    fn port_display() {
        let p = Port {
            name: "data_in".to_owned(),
            direction: Direction::Input,
            width: Some(Width {
                msb: vec!["31".to_owned()],
                lsb: vec!["0".to_owned()],
            }),
        };
        assert_eq!(p.to_string(), "input wire [31:0] data_in");
    }

    #[test]
    fn signal_display() {
        let s = Signal {
            name: "count".to_owned(),
            kind: SignalKind::Reg,
            width: None,
            attribute: None,
        };
        assert_eq!(s.to_string(), "reg count;");
    }

    #[test]
    fn signal_display_with_attribute() {
        let s = Signal {
            name: "ap_rst".to_owned(),
            kind: SignalKind::Wire,
            width: None,
            attribute: Some("max_fanout = 256".to_owned()),
        };
        assert_eq!(s.to_string(), "(* max_fanout = 256 *) wire ap_rst;");
    }

    #[test]
    fn module_instance_simple() {
        let inst = ModuleInstance::new("fifo", "fifo_0").with_ports(vec![
            PortArg::new("clk", Expr::ident("ap_clk")),
            PortArg::new("reset", Expr::ident("ap_rst_n")),
        ]);
        let text = inst.to_string();
        assert!(text.contains("fifo fifo_0 ("), "got: {text}");
        assert!(text.contains(".clk(ap_clk)"), "got: {text}");
        assert!(text.contains(".reset(ap_rst_n)"), "got: {text}");
    }

    #[test]
    fn module_instance_with_params() {
        let inst = ModuleInstance::new("fifo", "fifo_0")
            .with_params(vec![ParamArg::new("WIDTH", Expr::int(32))])
            .with_ports(vec![PortArg::new("clk", Expr::ident("ap_clk"))]);
        let text = inst.to_string();
        assert!(text.contains("#("), "got: {text}");
        assert!(text.contains(".WIDTH(32)"), "got: {text}");
    }

    #[test]
    fn continuous_assign_display() {
        let a = ContinuousAssign::new(Expr::ident("out"), Expr::ident("in"));
        assert_eq!(a.to_string(), "assign out = in;");
    }

    #[test]
    fn always_posedge() {
        let mut block = AlwaysBlock::posedge(
            "ap_clk",
            vec![Statement::NonblockingAssign {
                lhs: Expr::ident("q"),
                rhs: Expr::ident("d"),
            }],
        );
        let text = block.to_string();
        assert!(
            text.contains("always @(posedge ap_clk) begin"),
            "got: {text}"
        );
        assert!(text.contains("q <= d;"), "got: {text}");
        assert!(text.contains("end"), "got: {text}");
        block.clk = "\\clk[0]".into();
        assert!(block
            .to_string()
            .contains("always @(posedge \\clk[0] ) begin"));
    }

    #[test]
    fn case_statement() {
        let block = AlwaysBlock::posedge(
            "clk",
            vec![Statement::Case {
                expr: Expr::ident("state"),
                items: vec![
                    CaseItem::new(
                        Expr::int_const(2, 0),
                        vec![Statement::NonblockingAssign {
                            lhs: Expr::ident("state"),
                            rhs: Expr::int_const(2, 1),
                        }],
                    ),
                    CaseItem::new(
                        Expr::int_const(2, 1),
                        vec![Statement::NonblockingAssign {
                            lhs: Expr::ident("state"),
                            rhs: Expr::int_const(2, 2),
                        }],
                    ),
                ],
                default: vec![Statement::NonblockingAssign {
                    lhs: Expr::ident("state"),
                    rhs: Expr::int_const(2, 0),
                }],
            }],
        );
        let text = block.to_string();
        assert!(text.contains("case (state)"), "got: {text}");
        assert!(text.contains("2'd0: begin"), "got: {text}");
        assert!(text.contains("default: begin"), "got: {text}");
        assert!(text.contains("endcase"), "got: {text}");
    }
}
