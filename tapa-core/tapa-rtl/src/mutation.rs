//! Hybrid mutation API for `VerilogModule`.
//!
//! Preserves the parsed interface (ports, signals, params) as
//! structured AST while keeping the module body as raw text. Supports
//! adding/removing ports, signals, instances, and logic by manipulating
//! both the structured interface and the raw body text.

use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::num::NonZeroUsize;

use crate::builder::{Expr, ModuleInstance, NamedArg};
use crate::error::BuilderError;
use crate::module::{identifier, SignalSyntax};
use crate::port::{Direction, Port, Width, Widths};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

/// Generated logic is appended in three groups in Verilog emission order.
#[derive(Clone, Default)]
struct Logic {
    instances: Vec<ModuleInstance>,
    assignments: Vec<(Expr, Expr)>,
    registers: Vec<(Box<str>, Box<str>, Expr)>,
}

/// A typed interface, editable body and generated logic.
#[derive(Clone)]
pub struct MutableModule {
    /// Parsed declarations. Use `declarations` to check and append new ones.
    pub inner: VerilogModule,
    /// Editable body text. Storage declared here is checked on emission.
    pub body_text: String,
    preserve_syntax: bool,
    logic: Logic,
}

/// A port and a signal can share a name. Keep the first of each kind.
#[derive(Default)]
struct Positions {
    // One-based indices leave room for the claim without widening the table.
    port: Option<NonZeroUsize>,
    signal: Option<NonZeroUsize>,
    claimed: bool,
}

/// An append-only view of one module's declarations. Borrowing the module
/// exclusively prevents renames or removals from invalidating the index.
pub struct Declarations<'a> {
    name: &'a str,
    widths: Widths<'a>,
    ports: &'a mut Vec<Port>,
    signals: &'a mut Vec<Signal>,
    syntax: &'a mut BTreeMap<Box<str>, SignalSyntax>,
    logic: &'a mut Logic,
    names: HashMap<Box<str>, Positions>,
}

fn checked_name(name: &str) -> Result<&str, BuilderError> {
    let key = identifier(name);
    (!key.is_empty())
        .then_some(key)
        .ok_or(BuilderError::EmptyName)
}

fn check_args<'a, const PARAMETER: bool>(
    args: &'a [NamedArg<PARAMETER>],
    seen: &mut HashSet<&'a str>,
) -> Result<(), BuilderError> {
    use BuilderError::{DuplicateParameter, DuplicatePort};
    seen.clear();
    seen.reserve(args.len());
    for arg in args {
        if !seen.insert(checked_name(&arg.name)?) {
            let error = if PARAMETER {
                DuplicateParameter
            } else {
                DuplicatePort
            };
            return Err(error(arg.name.clone()));
        }
    }
    Ok(())
}

impl Declarations<'_> {
    /// Whether an existing or newly declared port owns this Verilog identifier.
    pub fn has_port(&self, name: &str) -> bool {
        self.names
            .get(identifier(name))
            .is_some_and(|p| p.port.is_some())
    }

    /// Reserve a pin name for one connection in this batch. A declaration
    /// may precede or follow that connection without consuming the claim.
    pub fn claim_pin(&mut self, name: &str) -> Result<(), BuilderError> {
        let key = checked_name(name)?;
        let owner = match self.names.get_mut(key) {
            Some(owner) => owner,
            None => self.names.entry(key.into()).or_default(),
        };
        if owner.claimed {
            return Err(BuilderError::DuplicatePort(key.into()));
        }
        owner.claimed = true;
        Ok(())
    }

    /// Add a port, rejecting duplicates.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        self.declare_port(port, false)
    }

    /// Reuse an existing port when its direction and known width agree.
    pub fn require_port(&mut self, port: Port) -> Result<(), BuilderError> {
        self.declare_port(port, true)
    }

    fn declare_port(&mut self, port: Port, reuse: bool) -> Result<(), BuilderError> {
        let position = self
            .names
            .entry(checked_name(&port.name)?.into())
            .or_default();
        if !reuse && position.port.is_some() {
            return Err(BuilderError::DuplicatePort(port.name));
        }
        let widths = &self.widths;
        let width = port.width.as_ref();
        if let Some(i) = position.signal {
            let signal = &self.signals[i.get() - 1];
            if !widths.storage_matches(width, signal).unwrap_or(!reuse) {
                return Err(conflict(self.name, signal, &port));
            }
        }
        if let Some(i) = position.port {
            let existing = &self.ports[i.get() - 1];
            if existing.direction != port.direction
                || widths.same(existing.width.as_ref(), width) != Some(true)
            {
                return Err(conflict(self.name, existing, &port));
            }
            return Ok(());
        }
        position.port = NonZeroUsize::new(self.ports.len() + 1);
        self.ports.push(port);
        Ok(())
    }

    /// Add a signal, rejecting duplicates.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        self.declare_signal(signal, false).map(drop)
    }

    /// Declare a compatible wire and borrow its synthesis attribute.
    /// The name stays fixed until the declaration batch ends.
    pub fn require_wire(
        &mut self,
        name: impl Into<String>,
        bits: u32,
    ) -> Result<&mut Option<String>, BuilderError> {
        let signal = Signal::new(name, SignalKind::Wire, Width::bits(bits));
        Ok(&mut self.declare_signal(signal, true)?.attribute)
    }

    fn declare_signal(&mut self, signal: Signal, reuse: bool) -> Result<&mut Signal, BuilderError> {
        let key = checked_name(&signal.name)?;
        let position = self.names.entry(key.into()).or_default();
        if !reuse && position.signal.is_some() {
            return Err(BuilderError::DuplicateSignal(signal.name));
        }
        let widths = &self.widths;
        let width = signal.width.as_ref();
        if let Some(i) = position.port {
            let port = &self.ports[i.get() - 1];
            if widths.storage_matches(port.width.as_ref(), &signal) == Some(false) {
                return Err(conflict(self.name, port, &signal));
            }
        }
        if let Some(index) = position.signal {
            let existing = &self.signals[index.get() - 1];
            if existing.kind != signal.kind
                || widths.same(existing.width.as_ref(), width) == Some(false)
            {
                return Err(conflict(self.name, existing, &signal));
            }
            return Ok(&mut self.signals[index.get() - 1]);
        }
        self.syntax.remove(key);
        position.signal = NonZeroUsize::new(self.signals.len() + 1);
        Ok(self.signals.push_mut(signal))
    }

    /// Add a module instance to the body.
    pub fn add_instance(&mut self, instance: ModuleInstance) {
        self.logic.instances.push(instance);
    }

    /// Drive a net or part-select continuously.
    pub fn assign(&mut self, lhs: Expr, rhs: Expr) {
        self.logic.assignments.push((lhs, rhs));
    }

    /// Drive a complete named signal continuously.
    pub fn drive(&mut self, name: impl Into<String>, value: Expr) {
        self.assign(Expr::ident(name), value);
    }

    /// Sample `value` into `output` on each rising edge of `clock`.
    pub fn register(&mut self, clock: &str, output: &str, value: Expr) {
        self.logic
            .registers
            .push((clock.into(), output.into(), value));
    }
}

impl Widths<'_> {
    // The emitter folds storage into the port in either declaration order.
    // An unbounded reg marks storage without imposing a separate range.
    fn storage_matches(&self, port: Option<&Width>, signal: &Signal) -> Option<bool> {
        if signal.kind == SignalKind::Reg && signal.width.is_none() {
            return Some(true);
        }
        self.same(port, signal.width.as_ref())
    }

    // A generated port must match the retained physical declaration.
    // Internal wires keep an opaque HLS range unless it provably conflicts.
    fn same(&self, left: Option<&Width>, right: Option<&Width>) -> Option<bool> {
        if left == right {
            return Some(true);
        }
        Some(self.resolve(left)? == self.resolve(right)?)
    }
}

fn conflict(name: &str, existing: &impl ToString, required: &impl ToString) -> BuilderError {
    BuilderError::ConflictingDeclaration {
        module: name.to_owned(),
        existing: existing.to_string(),
        required: required.to_string(),
    }
}

impl MutableModule {
    /// Build a fresh module from typed ports without retaining source text.
    pub fn from_ports(name: &str, ports: Vec<Port>) -> Result<Self, crate::ParseError> {
        VerilogModule::generated(name, ports).map(Self::from_interface)
    }

    /// Create a mutable module from a parsed `VerilogModule`.
    ///
    /// Preserve leading declaration qualifiers, dimensions and initializers
    /// even when an output declares its storage separately. Keep the
    /// editable body and surrounding modules.
    pub fn from_parsed(module: VerilogModule) -> Self {
        Self {
            body_text: module.body().to_owned(),
            preserve_syntax: true,
            ..Self::from_interface(module)
        }
    }

    /// Start with the typed interface and no original initializers or body.
    /// Modules around the selected one remain intact.
    pub fn from_interface(module: VerilogModule) -> Self {
        Self {
            body_text: String::new(),
            preserve_syntax: false,
            inner: module,
            logic: Logic::default(),
        }
    }

    /// Rebuild an upper task from the typed HLS interface. Its body drives
    /// no outputs after replacement. A generated AXI-Lite slave owns all
    /// internal signals in its shell.
    #[must_use]
    pub fn from_upper_task(module: &VerilogModule, control_s_axi: bool) -> Self {
        let mut upper = Self::from_interface(VerilogModule {
            name: module.name.clone(),
            fifos: module.fifos.clone(),
            leaf_ports: module.leaf_ports.clone(),
            ports: module.ports.clone(),
            parameters: module.parameters.clone(),
            signals: if control_s_axi {
                Vec::new()
            } else {
                module.signals.clone()
            },
            port_syntax: BTreeMap::new(),
            signal_syntax: BTreeMap::new(),
            original: module.original.clone(),
        });
        upper.cleanup_hls_artifacts();
        upper.demote_output_port_regs_to_wires();
        for signal in &mut upper.inner.signals {
            if crate::module::is_handshake_output(&signal.name) {
                signal.kind = SignalKind::Wire;
            }
        }
        upper
    }

    /// Index the current declarations once for a batch of ports and wires.
    pub fn declarations(&mut self) -> Declarations<'_> {
        let (ports, signals) = (&mut self.inner.ports, &mut self.inner.signals);
        let mut names = HashMap::<Box<str>, Positions>::with_capacity(ports.len() + signals.len());
        // Reverse insertion retains the first declaration in each namespace.
        for (i, p) in ports.iter().enumerate().rev() {
            names.entry(identifier(&p.name).into()).or_default().port = NonZeroUsize::new(i + 1);
        }
        for (i, s) in signals.iter().enumerate().rev() {
            names.entry(identifier(&s.name).into()).or_default().signal = NonZeroUsize::new(i + 1);
        }
        Declarations {
            name: &self.inner.name,
            widths: Widths::new(&self.inner.parameters),
            ports,
            signals,
            syntax: &mut self.inner.signal_syntax,
            logic: &mut self.logic,
            names,
        }
    }

    /// Mark a port for removal by name.
    pub fn remove_port(&mut self, name: &str) {
        let name = identifier(name);
        self.inner.port_syntax.remove(name);
        self.inner.ports.retain(|p| identifier(&p.name) != name);
    }

    /// Drop stale port-named reg declarations for output ports.
    ///
    /// Upper-task instrumentation replaces the original HLS body with
    /// child/FSM wiring. Output ports that were regs in the removed body
    /// are then driven by continuous assignments or submodule outputs and
    /// must be emitted as nets.
    pub fn demote_output_port_regs_to_wires(&mut self) {
        self.inner
            .port_syntax
            .retain(|_, s| s.kind != Some(SignalKind::Reg));
        let output_ports = LazyCell::new(|| {
            self.inner
                .ports
                .iter()
                .filter(|p| p.direction == Direction::Output)
                .map(|p| identifier(&p.name))
                .collect::<HashSet<_>>()
        });
        self.inner
            .signals
            .retain(|s| !(s.kind == SignalKind::Reg && output_ports.contains(identifier(&s.name))));
    }

    /// Remove HLS FSM, blocking, clock-enable and inverted-reset signals,
    /// register slices, initial blocks and placeholder handshake assignments.
    pub fn cleanup_hls_artifacts(&mut self) {
        self.inner
            .signals
            .retain(|s| !crate::parser::is_hls_signal(&s.name));
        self.inner
            .parameters
            .retain(|p| !identifier(&p.name).starts_with("ap_ST_fsm_"));
        if let Some(cleaned) = crate::parser::clean_hls_body(&self.body_text) {
            self.body_text = cleaned;
        }
    }

    /// Emit the complete module as Verilog text.
    ///
    /// Check added instances against each other and the declared names.
    /// Reject preserved module-scope declarations emitted a second time.
    pub fn emit(&self) -> Result<String, BuilderError> {
        self.emit_with_instance_attribute(None)
    }

    /// Attach the same synthesis attribute to every added instance.
    /// Instances in the original body are unchanged.
    pub fn emit_with_instance_attribute(
        &self,
        attribute: Option<&str>,
    ) -> Result<String, BuilderError> {
        self.check_instances()?;
        let storage = self.inner.port_storage(&self.body_text)?;
        let mut out =
            crate::emit::declarations(&self.inner, self.preserve_syntax, storage).to_string();
        let body = self.body_text.trim();
        if !body.is_empty() {
            let _ = writeln!(out, "{body}\n");
        }
        let mut names = HashSet::new();
        for inst in &self.logic.instances {
            check_args(&inst.ports, &mut names)?;
            check_args(&inst.params, &mut names)?;
            if let Some(attribute) = attribute {
                let _ = write!(out, "(* {attribute} *) ");
            }
            let _ = writeln!(out, "{inst}");
        }
        for (lhs, rhs) in &self.logic.assignments {
            let _ = writeln!(out, "assign {lhs} = {rhs};");
        }
        for (clock, output, rhs) in &self.logic.registers {
            let (clock, lhs) = (crate::emit::ident(clock), crate::emit::ident(output));
            let _ = writeln!(
                out,
                "always @(posedge {clock}) begin\n  {lhs} <= {rhs};\nend\n"
            );
        }

        let _ = writeln!(out, "endmodule //{}", self.inner.name);

        // Upper tasks replace each equivalent conditional declaration.
        // Keep its enclosing directives and unrelated modules intact.
        let raw = &self.inner.original;
        let mut tail = raw.declaration.end;
        if !self.preserve_syntax {
            let rendered = raw.declaration.start..out.len();
            for alt in &raw.alternatives {
                let declaration = &alt.original.declaration;
                out.push_str(&self.inner.source()[tail..declaration.start]);
                out.extend_from_within(rendered.clone());
                tail = declaration.end;
            }
        }
        out.push_str(&self.inner.source()[tail..]);
        Ok(out)
    }

    // Ports and their backing storage can share a name. Instances cannot.
    // Index only new instances, even for a large retained HLS header.
    fn check_instances(&self) -> Result<(), BuilderError> {
        if self.logic.instances.is_empty() {
            return Ok(());
        }
        let conflict = |name: &str| BuilderError::ConflictingInstance {
            module: self.inner.name.clone(),
            name: name.to_owned(),
        };
        let mut instances = HashSet::with_capacity(self.logic.instances.len());
        for inst in &self.logic.instances {
            checked_name(&inst.module_name)?;
            let key = checked_name(&inst.instance_name)?;
            if !instances.insert(key) {
                return Err(conflict(key));
            }
        }
        for name in self.inner.declared_names() {
            if instances.contains(name) {
                return Err(conflict(name));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{Expr, ParamArg, PortArg};
    use crate::port::Width;
    use crate::signal::SignalKind::Reg;

    fn mutable(source: &str) -> MutableModule {
        MutableModule::from_parsed(VerilogModule::parse(source).unwrap())
    }

    #[test]
    fn fresh_declarations_reject_duplicates_in_both_namespaces() {
        use BuilderError::{DuplicatePort, DuplicateSignal, EmptyName};
        let mut mm = mutable(
            "module Leaf(ap_clk,ap_done); input ap_clk; output ap_done; reg ap_done; endmodule",
        );
        let port = |name| Port::new(name, Direction::Input, None);
        let reg = |name| Signal::new(name, Reg, None);
        let mut pins = mm.declarations();
        assert!(matches!(
            pins.add_port(port("ap_clk")),
            Err(DuplicatePort(_))
        ));
        assert!(matches!(
            pins.add_signal(reg("ap_done")),
            Err(DuplicateSignal(_))
        ));
        assert!(matches!(pins.add_port(port("")), Err(EmptyName)));
        assert!(matches!(pins.add_port(port(r"\ ")), Err(EmptyName)));

        // A fresh port and its storage can coexist. An escaped spelling
        // of either must still find the first declaration in the batch.
        assert!(matches!(pins.add_signal(reg("")), Err(EmptyName)));
        pins.claim_pin("flag").unwrap();
        pins.add_port(port("flag")).unwrap();
        pins.add_signal(reg(r"\flag ")).unwrap();
        assert!(matches!(
            pins.add_port(port(r"\flag")),
            Err(DuplicatePort(_))
        ));
        assert!(matches!(
            pins.add_signal(reg("flag")),
            Err(DuplicateSignal(_))
        ));
        pins.require_port(port("flag")).unwrap();
        assert!(matches!(pins.claim_pin(r"\flag "), Err(DuplicatePort(_))));
        pins.require_wire("flag", 1).unwrap_err();

        pins.add_instance(ModuleInstance::new("Child", "child").with_ports(vec![
            PortArg::signal("enable", "flag"),
            PortArg::signal(r"\enable ", "ap_clk"),
        ]));
        mm.declarations().claim_pin("flag").unwrap();
        assert!(matches!(mm.emit(), Err(DuplicatePort(_))));
        let mut parent = mutable("module Parent(); endmodule");
        parent
            .declarations()
            .add_instance(ModuleInstance::new("Child", "u").with_params(vec![
                ParamArg::int("WIDTH", 13_u32),
                ParamArg::int(r"\WIDTH ", 115_u32),
            ]));
        assert!(matches!(
            parent.emit(),
            Err(BuilderError::DuplicateParameter(_))
        ));
    }

    #[test]
    fn generated_wiring_preserves_compatible_hls_ranges_and_rejects_truncation() {
        let source = r"module Top #(parameter W=32)(input [0:0] \flag , output [W-1:0] data);
                      wire [W-1:0] addr; wire [(W << 1)-1:0] opaque; reg busy; endmodule";
        let mut mm = mutable(source);
        let before = mm.emit().unwrap();
        let mut pins = mm.declarations();
        pins.require_port(Port::new("flag", Direction::Input, None))
            .unwrap();
        pins.require_port(Port::new("data", Direction::Output, Width::bits(32)))
            .unwrap();
        pins.require_wire("addr", 32).unwrap();
        pins.require_wire("opaque", 64).unwrap();
        pins.require_port(Port::new(r"\data ", Direction::Output, Width::bits(32)))
            .unwrap();
        pins.require_wire(r"\addr", 32).unwrap();
        for conflict in [
            pins.add_port(Port::new("addr", Direction::Input, Width::bits(12)))
                .unwrap_err(),
            pins.add_signal(Signal::new(r"\data ", SignalKind::Wire, Width::bits(12)))
                .unwrap_err(),
            pins.require_wire("addr", 64).unwrap_err(),
            pins.require_wire("busy", 1).unwrap_err(),
            pins.require_wire("data", 1).unwrap_err(),
            pins.require_wire(r"\data", 1).unwrap_err(),
            pins.require_port(Port::new("addr", Direction::Input, None))
                .unwrap_err(),
        ] {
            assert!(matches!(
                conflict,
                BuilderError::ConflictingDeclaration { .. }
            ));
        }
        assert_eq!(mm.emit().unwrap(), before);

        // Each batch sees all previous edits, including a direct rename.
        let mut single = mm.clone();
        let mut batch = mm.declarations();
        batch.require_wire("fifo", 32).unwrap();
        batch.require_wire("fifo", 32).unwrap();
        mm.inner.signals.last_mut().unwrap().name = "old".to_owned();
        let mut batch = mm.declarations();
        batch.require_wire("fifo", 16).unwrap();
        let conflict = batch.require_wire("fifo", 32).unwrap_err();
        assert!(matches!(
            conflict,
            BuilderError::ConflictingDeclaration { .. }
        ));
        let mut pins = single.declarations();
        pins.require_wire("old", 32).unwrap();
        pins.require_wire("fifo", 16).unwrap();
        assert_eq!(mm.emit().unwrap(), single.emit().unwrap());

        // A failed port or wire does not reserve the next index. A later
        // declaration can still add compatible storage under the same name.
        let mut batch = mm.declarations();
        let port = |width| Port::new("fifo", Direction::Output, Width::bits(width));
        batch.require_port(port(8)).unwrap_err();
        batch.require_wire(r"\fifo", 8).unwrap_err();
        batch
            .require_port(Port::new("next", Direction::Input, None))
            .unwrap();
        batch.require_port(port(16)).unwrap();
        batch
            .require_port(Port::new(r"\fifo", Direction::Output, Width::bits(16)))
            .unwrap();
        batch.require_wire(r"\next", 16).unwrap_err();
        batch.require_wire("other", 32).unwrap();
        batch.require_wire("next", 1).unwrap();
        assert_eq!(mm.inner.ports.last(), Some(&port(16)));
        assert_eq!(mm.inner.signals.last().unwrap().name, "next");
    }

    #[test]
    fn emit_preserves_instances_before_procedural_body() {
        let declarations = "
module HasAdapter (
    ap_clk,
    out
);
input ap_clk;
output out;
wire internal;";
        // A bare `);` also terminates the adapter instance.
        let body = "adapter #(
    .WIDTH(1))
adapter_U(
    .I(ap_clk),
    .O(internal)
);

always @(*) begin
end

assign out = internal;
";
        let source = format!("{declarations}\n\n{body}endmodule\n");
        let emitted = mutable(&source).emit().unwrap();
        assert!(emitted.contains(body), "{emitted}");
    }

    #[test]
    fn emit_folds_duplicate_output_reg_port_declarations() {
        let source = "
module HlsStyle (
    ap_done,
    ap_ready
);
output ap_done;
output ap_ready;
reg \\ap_done ;
wire ap_ready;

always @(*) begin
    ap_done = 1'b1;
end

assign ap_ready = ap_done;
endmodule
";
        let mm = mutable(source);
        let emitted = mm.emit().unwrap();
        assert!(
            emitted.contains("output reg ap_done"),
            "procedurally assigned output reg should be folded into the ANSI port:\n{emitted}"
        );
        assert!(
            !emitted.contains("\nreg "),
            "duplicate port-name reg declaration should be skipped:\n{emitted}"
        );
        assert!(
            !emitted.contains("\nwire ap_ready;"),
            "duplicate port-name wire declaration should be skipped:\n{emitted}"
        );

        let signed = source.replace("output ap_done;", "output signed ap_done;");
        let rtl = mutable(&signed).emit().unwrap();
        assert!(rtl.contains("output signed ap_done;"), "{rtl}");
        assert!(rtl.contains(r"reg \ap_done ;"), "{rtl}");
    }

    #[test]
    fn body_extraction_skips_compact_reg_declarations() {
        let source = "
module CompactHlsStyle (
    out
);
output out;
reg[3:0] out;
wire[3:0] tmp;

assign tmp = out;
endmodule
";
        assert_eq!(mutable(source).body_text, "\n\nassign tmp = out;\n");
    }

    #[test]
    fn body_boundaries_follow_syntax_and_preserve_original_statements() {
        for (source, expected_body) in [
            (
                "module Compact(input i, output o); wire tmp; assign o = i; endmodule",
                " assign o = i; ",
            ),
            (
                "module Multiline(input i, output o);\n\
                 wire [\n3:\n0] first,\nsecond;\n\
                 // endmodule belongs to this comment\n\
                 (* keep = \"true\" *) assign o = i;\n\
                 endmodule // endmodule belongs to the trailing comment",
                "\n// endmodule belongs to this comment\n\
                 (* keep = \"true\" *) assign o = i;\n",
            ),
            (
                "module Portless;\nwire tmp;\n\
                 initial $display(\"endmodule\");\n\
                 endmodule",
                "\ninitial $display(\"endmodule\");\n",
            ),
        ] {
            let mm = mutable(source);
            assert_eq!(
                mm.body_text, expected_body,
                "body extraction must preserve source slices:\n{source}"
            );
            let emitted = mm.emit().unwrap();
            let reparsed = VerilogModule::parse(&emitted).unwrap();
            assert_eq!(
                reparsed.ports, mm.inner.ports,
                "interface survives emission"
            );
            assert_eq!(
                reparsed.signals, mm.inner.signals,
                "declaration prefixes must not be duplicated in the body"
            );
        }
    }

    #[test]
    fn preserve_each_port_declarator_when_editing_logic() {
        let input = "input wire signed [3:0] i [0:1]";
        let regs = "output reg signed [3:0] q = -1, r = 0";
        let others = [
            "output var signed [3:0] s = -2",
            "output var signed [$bits(int)-1:0] t = -3",
            "output logic signed [3:0] u = -4",
            "output var logic signed [3:0] v = -5",
            "output bit [3:0] b = 6",
            "output int n = 7",
            "output tri0 pd",
            "input wire integer count [0:1]",
        ];
        for header in [
            format!("({input}, {regs}, {});", others.join(", ")),
            format!(
                "(i,q,r,s,t,u,v,b,n,pd,count); {input}; {regs}; {};",
                others.join("; ")
            ),
        ] {
            let source = format!("module Stage{header} always @(i[0]) q <= i[0] >>> 1; endmodule");
            let module = VerilogModule::parse(&source).unwrap();
            let rtl = MutableModule::from_parsed(module.clone()).emit().unwrap();
            assert!(rtl.contains(input), "{rtl}");
            assert!(rtl.contains("output reg signed [3:0] q = -1"), "{rtl}");
            assert!(rtl.contains("output reg signed [3:0] r = 0"), "{rtl}");
            for pin in others {
                assert!(rtl.contains(pin), "{rtl}");
            }
            let replacement = MutableModule::from_interface(module).emit().unwrap();
            assert!(!replacement.contains('='), "{replacement}");
            assert!(replacement.contains("output reg [3:0] v"), "{replacement}");
            assert!(replacement.contains("output reg [3:0] b"), "{replacement}");
        }
    }

    #[test]
    fn separate_logic_storage_keeps_non_ansi_port_declarations() {
        let body = "logic [3:0] q = -1, r = 0; var logic [3:0] s; always @* s = q >>> 1;";
        let mut edit = mutable(&format!(
            "module Stage(q,r,s); output signed [3:0] q,r; output [3:0] s; {body} endmodule"
        ));
        assert!(edit.inner.signals.is_empty());
        let rtl = edit.emit().unwrap();
        assert!(
            rtl.contains("output signed [3:0] q;\noutput signed [3:0] r;\noutput [3:0] s;"),
            "{rtl}"
        );
        assert!(rtl.contains(body), "{rtl}");

        let mut inserted =
            mutable("module Stage(output signed [3:0] q,r, output [3:0] s); endmodule");
        inserted.body_text = body.into();
        assert_eq!(inserted.emit().unwrap(), rtl);

        edit.declarations().require_wire(r"\q", 4).unwrap();
        assert!(matches!(
            edit.emit(),
            Err(BuilderError::DuplicateSignal(name)) if name == "q"
        ));
        edit.body_text.clear();
        edit.emit().unwrap();
    }

    #[test]
    fn standalone_declarators_survive_edits_but_not_logic_replacement() {
        let source = r#"module Stage(i, o, q, debug);
input [7:0] i;
output [7:0] o;
output signed [3:0] q, debug;
(* keep = "true" *) reg signed [3:0] seed = -1, mem [0:3];
wire signed [3:0][0:0] lo = i[3:0] , sum = lo + seed;
reg signed [3:0] q = seed;
wire signed [3:0] debug = sum;
assign o = {sum, mem[0]};
endmodule"#;
        let module = VerilogModule::parse(source).unwrap();
        let mut edit = MutableModule::from_parsed(module.clone());
        let lo = edit
            .inner
            .signals
            .iter_mut()
            .find(|s| s.name == "lo")
            .unwrap();
        lo.width = Width::bits(8);
        lo.attribute = Some("max_fanout = 4".into());
        let rtl = edit.emit().unwrap();
        assert!(
            rtl.contains(
                r#"(* keep = "true" *) reg signed [3:0] seed = -1;
(* keep = "true" *) reg signed [3:0] mem [0:3];
(* max_fanout = 4 *) wire signed [7:0][0:0] lo = i[3:0];
wire signed [3:0][0:0] sum = lo + seed;
reg signed [3:0] q = seed;
wire signed [3:0] debug = sum;"#
            ),
            "{rtl}"
        );
        assert!(rtl.contains("output signed [3:0] q;"), "{rtl}");
        assert!(rtl.contains("output signed [3:0] debug;"), "{rtl}");
        let replacement = MutableModule::from_interface(module).emit().unwrap();
        assert!(!replacement.contains('='), "{replacement}");
    }

    /// A `localparam` is not an interface parameter, and a Verilog-2001
    /// `#(...)` header cannot hold one, so the leading declarations end at
    /// it and it stays in the body where the source wrote it.
    #[test]
    fn emit_keeps_a_leading_localparam_in_the_body() {
        let source = "module LeadLocal(input a, output o);\nwire w;\nlocalparam L = 1;\n\
                      assign o = a;\nendmodule\n";
        let emitted = mutable(source).emit().unwrap();
        assert_eq!(emitted.matches("localparam L").count(), 1, "{emitted}");
        assert_eq!(emitted.matches("wire w;").count(), 1, "{emitted}");
        VerilogModule::parse(&emitted).unwrap_or_else(|e| panic!("{e}\n{emitted}"));
    }

    /// Every module-scope port, parameter, and wire/reg is parsed into the
    /// interface, but only the leading declarations leave the body, so one
    /// after the first statement or inside `ifdef` would be emitted twice.
    /// Procedural and generate-scope wire/regs are not module signals and
    /// stay put.
    #[test]
    fn emit_rejects_declarations_left_in_the_body() {
        for (source, late) in [
            (
                "module Late(input i, output o);\nassign o = i;\nwire late;\nendmodule\n",
                "late",
            ),
            (
                "module Guarded(input i, output o);\n`ifdef SIM\nreg guarded;\n`endif\n\
                 assign o = i;\nendmodule\n",
                "guarded",
            ),
            (
                "module LatePort(i, o);\ninput i;\nassign o = i;\noutput o;\nendmodule\n",
                "o",
            ),
            (
                "module GuardedPort(i, o);\ninput i;\n`ifdef SIM\noutput o;\n`endif\n\
                 assign o = i;\nendmodule\n",
                "o",
            ),
            (
                "module LateParam(input i, output o);\nassign o = i;\nparameter W = 1;\n\
                 endmodule\n",
                "W",
            ),
            (
                "module GuardedParam(input i, output o);\n`ifdef SIM\nparameter W = 1;\n\
                 `endif\nassign o = i;\nendmodule\n",
                "W",
            ),
        ] {
            let mut mm = mutable(source);
            let err = mm.emit().unwrap_err();
            assert!(
                matches!(&err, BuilderError::DeclaredInBody { name, .. } if name == late),
                "{source}\n{err:?}"
            );
            mm.body_text.clear();
            mm.emit().expect("a cleared body declares nothing twice");
        }

        let scoped = "module Scoped(input clk);\nwire own;\n\
                      always @(posedge clk) begin : blk\n  reg local_r;\nend\n\
                      generate\nif (1) begin : g\n  wire gen_w;\nend\nendgenerate\nendmodule\n";
        let emitted = mutable(scoped).emit().unwrap();
        for decl in ["wire own;", "reg local_r;", "wire gen_w;"] {
            assert_eq!(emitted.matches(decl).count(), 1, "{decl}:\n{emitted}");
        }
    }

    #[test]
    fn conditional_tasks_share_an_interface_across_upper_and_alias_edits() {
        let src =
            "`ifdef FIRST\nmodule Top(input [7:0] i,output [7:0] o); assign o = 0; endmodule\n\
            `else\nmodule \\Top (i,o); input [3+4:0] i; output [7:0] o; assign o = ~i; endmodule\n\
            `endif\n";
        let top = VerilogModule::parse_task(src, "Top").unwrap();
        assert!(!top.unconditionally_zero_driven_names().contains("o"));
        let mut upper = MutableModule::from_upper_task(&top, false);
        upper.declarations().drive("o", Expr::ident("i"));
        let rtl = upper.emit().unwrap();
        assert_eq!(rtl.matches("assign o = i;").count(), 2, "{rtl}");
        let rtl = top
            .with_port_aliases(|name| (name == "i").then(|| "external".into()))
            .unwrap();
        assert_eq!(rtl.matches("assign i = external;").count(), 2, "{rtl}");
        assert!(rtl.contains("assign o = ~i;"), "{rtl}");
        VerilogModule::parse_task(&src.replace("3+4", "8"), "Top")
            .expect_err("different port widths");
    }

    #[test]
    fn emit_preserves_modules_after_the_first_and_trailing_text() {
        let tail = concat!(
            "// between modules: endmodule\n",
            "module Second(a);\n",
            "  input a;\n",
            "  wire [3:0] keep_me = 4'b0;\n",
            "endmodule : Second\n",
            "// final trailing text mentioning endmodule\n",
            "`ifdef UNUSED\n",
            "`endif\n\n  ",
        );
        let body = "assign o = i; // endmodule inside a body comment\n\
                    initial $display(\"endmodule inside a string\");\n";
        let source =
            format!("module First(input i, output o);\nwire tmp;\n{body}endmodule\n{tail}");
        let mut mm = mutable(&source);
        assert_eq!(mm.body_text, format!("\n{body}"));
        mm.declarations().drive("tmp", Expr::ident("i"));
        let emitted = mm.emit().unwrap();

        let (first, _) = emitted
            .split_once("\nendmodule")
            .expect("first module has a terminator");
        assert!(
            first.lines().any(|line| line.trim() == "assign tmp = i;"),
            "added statements must stay inside the first module:\n{emitted}"
        );
        assert_eq!(
            emitted.matches("\nendmodule").count(),
            2,
            "exactly two module terminators, no extra one appended:\n{emitted}"
        );
        assert!(
            emitted.ends_with(tail),
            "later modules and trailing text preserved byte-for-byte:\n{emitted}"
        );
        let reparsed = VerilogModule::parse(&emitted).unwrap();
        assert_eq!(reparsed.name, "First", "emitted text stays parseable");
    }

    #[test]
    fn emit_folds_added_output_reg_port_declarations() {
        let module =
            VerilogModule::parse("module Generated(input \\clk[0] , input d);\nendmodule").unwrap();
        let generated = MutableModule::from_ports(&module.name, module.ports.clone()).unwrap();
        assert!(matches!(
            generated.inner.with_port_aliases(|_| None),
            Err(crate::ParseError::NoModuleFound)
        ));
        let mut mm = MutableModule::from_parsed(module);
        assert_eq!(generated.emit().unwrap(), mm.emit().unwrap());
        let mut pins = mm.declarations();
        pins.add_port(Port::new("child_ap_start", Direction::Output, None))
            .unwrap();
        pins.add_signal(Signal::new("child_ap_start", Reg, None))
            .unwrap();
        pins.register(r"\clk[0]", "child_ap_start", Expr::ident("d"));
        let emitted = mm.emit().unwrap();
        assert!(emitted.contains("always @(posedge \\clk[0] ) begin\n  child_ap_start <= d;\nend"));
        assert!(
            emitted.contains("output reg child_ap_start"),
            "added output reg should be folded into the ANSI port:\n{emitted}"
        );
        assert!(
            !emitted.contains("\nreg child_ap_start;"),
            "duplicate added reg declaration should be skipped:\n{emitted}"
        );
    }

    #[test]
    fn demote_output_port_regs_emits_net_ports() {
        for interface in [
            "(clk,q,r,y); input clk; output [7:0] q,r; reg [7:0] q,r; output y;",
            "(clk,q,r,y); input clk; output reg [7:0] q,r; output y;",
            "(input clk, output reg [7:0] q,r, output /* reg */ y);",
        ] {
            let mut mm = mutable(&format!(
                "module Upper {interface} always @(posedge clk) begin q <= r; r <= q; end endmodule"
            ));
            let original = mm.emit().unwrap();
            assert!(original.contains("output wire y"), "{original}");
            mm.body_text.clear();
            mm.demote_output_port_regs_to_wires();
            let demoted = mm.emit().unwrap();
            for name in ["q", "r"] {
                assert!(
                    original.contains(&format!("output reg [7:0] {name}")),
                    "{original}"
                );
                assert!(
                    demoted.contains(&format!("output wire [7:0] {name}")),
                    "{demoted}"
                );
            }
            assert!(!demoted.contains("output reg"), "{demoted}");
        }
    }

    #[test]
    fn cleanup_respects_module_items_and_independent_assignments() {
        let source = r#"module DUT(output ap_idle, output ap_done, output data, output ready);
parameter \ap_ST_fsm_state1 = 1'b0;
wire \ap_rst_n_inv ;
wire data_blk_count, ap_CS_fsmuser, gmem_blk_n_AR, ap_CS_fsm_pp0_stage0;
initial begin
    if (1) begin $display("end"); end
end
hls_regslice_both instance_name (
    .clk(1'b0)
);
assign \ap_rst_n_inv = 1;
assign ap_idle = 1, data = data_blk_count, \ap_done = 0; assign ready = ap_CS_fsmuser;
user u(.ap_rst_n_inv(data));
initial begin_call(); // ap_rst_n_inv
endmodule"#;
        let mut mm = mutable(source);
        mm.cleanup_hls_artifacts();
        assert!(mm.inner.parameters.is_empty());
        assert_eq!(
            mm.inner
                .signals
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["data_blk_count", "ap_CS_fsmuser"]
        );
        assert_eq!(
            mm.body_text.trim(),
            "assign data = data_blk_count; assign ready = ap_CS_fsmuser;
user u(.ap_rst_n_inv(data));
initial begin_call(); // ap_rst_n_inv"
        );
    }

    #[test]
    fn parameter_and_range_operators_survive_comments_and_compaction() {
        let source = r#"module Expr #(
  parameter A = 4 | |1,
  parameter B = 11 + // keep the addend
                2,
  parameter C = 12 / /* " */ 2,
  parameter D = 1 < +2
) (input [3 - -2:0] x);
endmodule"#;
        let emitted = mutable(source).emit().unwrap();
        for expected in [
            "A = 4| |1",
            "B = 11+// keep the addend\n2",
            r#"C = 12/ /* " */2"#,
            "D = 1< +2",
            "[3- -2:0]",
        ] {
            assert!(emitted.contains(expected), "missing {expected}\n{emitted}");
        }
    }

    /// An escaped identifier ends at whitespace, so emission must keep a
    /// space between it and the punctuation that follows.
    #[test]
    fn escaped_identifiers_survive_emit_then_reparse() {
        let source = "\
module \\Escaped[0] #(parameter W = 4, parameter \\W-1 = 8) (
  \\range ,
  \\in[0] ,
  \\out.q ,
  \\q-n
);
input [\\W-1 :0] range;
input \\in[0] ;
output reg [\\W - 1:0] \\out.q ;
output \\q-n ;
wire \\w[1] ;
assign \\q-n = \\in[0] ;
endmodule
";
        let module = VerilogModule::parse(source).expect("parse");
        let mut mm = MutableModule::from_parsed(module);
        let mut pins = mm.declarations();
        pins.add_signal(Signal::new("\\out.q", Reg, None))
            .expect("port-shadowing reg");
        pins.add_instance(
            ModuleInstance::new("Child", "\\child[0]")
                .with_ports(vec![PortArg::new("\\in[0]", Expr::ident("\\w[1]"))]),
        );
        let emitted = mm.emit().unwrap();
        let reparsed = VerilogModule::parse(&emitted)
            .unwrap_or_else(|error| panic!("{error}\nemitted:\n{emitted}"));
        assert_eq!(reparsed.name, "\\Escaped[0]");
        assert_eq!(reparsed.ports, mm.inner.ports, "emitted:\n{emitted}");
        assert_eq!(reparsed.parameters, mm.inner.parameters);
        // `\W-1` names one parameter. `\W - 1` subtracts from another.
        for (name, bits) in [("range", 9), ("\\out.q", 4)] {
            let port = reparsed.find_port(name).unwrap();
            assert_eq!(
                crate::port::Widths::new(&reparsed.parameters).bits(port),
                Some(bits)
            );
        }
        assert!(
            reparsed.signals.iter().any(|s| s.name == "\\w[1]"),
            "emitted:\n{emitted}"
        );
        assert!(
            emitted.contains(".\\in[0] (\\w[1] )"),
            "emitted:\n{emitted}"
        );
    }

    #[test]
    fn instances_share_the_declaration_namespace_even_when_escaped() {
        let source =
            "module parent #(parameter COUNT=2) (input clk, output q); wire data; endmodule";
        let mut module = mutable(source);
        let mut pins = module.declarations();
        pins.add_signal(Signal::new("q", Reg, None)).unwrap();
        pins.add_instance(ModuleInstance::new("Child", "child"));
        module.emit().expect("an output can own its backing reg");
        for name in ["clk", "q", "COUNT", "data", "child"] {
            let mut duplicate = module.clone();
            duplicate
                .declarations()
                .add_instance(ModuleInstance::new("Child", format!("\\{name}")));
            let error = duplicate.emit().unwrap_err();
            assert!(
                matches!(&error, BuilderError::ConflictingInstance { name: found, .. } if found == name),
                "expected an instance conflict for {name}, got {error}"
            );
        }
    }
}
