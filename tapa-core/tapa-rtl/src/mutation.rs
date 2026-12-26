//! Hybrid mutation API for `VerilogModule`.
//!
//! Preserves the parsed interface (ports, signals, params) as
//! structured AST while keeping the module body as raw text. Supports
//! adding/removing ports, signals, instances, and logic by manipulating
//! both the structured interface and the raw body text.

use std::cell::LazyCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use crate::builder::{AlwaysBlock, ContinuousAssign, Expr, ModuleInstance};
use crate::error::BuilderError;
use crate::module::identifier;
use crate::port::{Direction, Port, Width};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

/// A mutable view of a `VerilogModule` that tracks additions and
/// body text modifications.
///
/// Ports and signals are mutated in place on `inner` (mirroring how
/// `cleanup_hls_artifacts`/`demote_*` already operate). Only append-only
/// fragments with no parsed original — instances, assigns, and always
/// blocks — are tracked separately.
#[derive(Clone)]
pub struct MutableModule {
    /// The parsed module; its `ports`/`signals`/`parameters` are mutated
    /// in place as the upper-task instrumentation adds/removes them.
    pub inner: VerilogModule,
    /// Raw body text between port declarations and `endmodule`.
    pub body_text: String,
    preserve_syntax: bool,
    /// New instances in emission order and whether each may move.
    added_instances: Vec<(ModuleInstance, bool)>,
    /// New continuous assigns to append.
    added_assigns: Vec<ContinuousAssign>,
    /// New always blocks to append.
    added_always: Vec<AlwaysBlock>,
}

/// A port and a signal can share a name. Keep the first of each kind.
#[derive(Default)]
struct Positions {
    port: Option<usize>,
    signal: Option<usize>,
}

/// An append-only view of one module's declarations. Borrowing the module
/// exclusively prevents renames or removals from invalidating the index.
pub struct Declarations<'a> {
    module: &'a mut MutableModule,
    names: HashMap<Box<str>, Positions>,
}

impl Declarations<'_> {
    /// Whether an existing or newly declared port owns this Verilog identifier.
    pub fn has_port(&self, name: &str) -> bool {
        self.names
            .get(identifier(name))
            .is_some_and(|p| p.port.is_some())
    }

    fn entry(&mut self, name: &str) -> (&mut MutableModule, &mut Positions) {
        let key = identifier(name).into();
        (self.module, self.names.entry(key).or_default())
    }

    /// Declare a fresh port, rejecting duplicate interface entries.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let (module, pos) = self.entry(&port.name);
        module.declare_port(port, pos, false)
    }

    /// Declare a fresh wire or register, rejecting duplicate storage.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        let (module, pos) = self.entry(&signal.name);
        module.declare_signal(signal, pos, false).map(drop)
    }

    /// Require a compatible port in the current interface.
    pub fn require_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let (module, pos) = self.entry(&port.name);
        module.declare_port(port, pos, true)
    }

    /// Require a compatible wire in the current interface.
    pub fn require_wire(&mut self, name: impl Into<String>, bits: u32) -> Result<(), BuilderError> {
        let signal = Signal::new(name, SignalKind::Wire, Width::bits(bits));
        let (module, pos) = self.entry(&signal.name);
        module.declare_signal(signal, pos, true).map(drop)
    }

    /// Drive a net without ending the declaration batch.
    pub fn drive(&mut self, name: impl Into<String>, value: Expr) {
        self.module.drive(name, value);
    }

    /// Append an instance without ending the declaration batch.
    pub fn add_instance(&mut self, instance: ModuleInstance) {
        self.module.add_instance(instance);
    }

    /// Permit the emitter to rename this instance on collision. Only
    /// use this for instances without hierarchical references.
    pub fn add_private_instance(&mut self, instance: ModuleInstance) {
        self.module.added_instances.push((instance, true));
    }

    /// Append a continuous assignment without ending the declaration batch.
    pub fn add_assign(&mut self, assign: ContinuousAssign) {
        self.module.add_assign(assign);
    }

    /// Append a clocked block without ending the declaration batch.
    pub fn add_always(&mut self, always: AlwaysBlock) {
        self.module.add_always(always);
    }
}

impl MutableModule {
    /// Create a mutable module from a parsed `VerilogModule`.
    ///
    /// Preserve leading declaration qualifiers, dimensions and initializers
    /// even when an output declares its storage separately. Keep the
    /// editable body and surrounding modules.
    pub fn from_parsed(module: VerilogModule) -> Self {
        Self {
            body_text: module.source()[module.original.body.clone()].to_owned(),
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
            added_instances: Vec::new(),
            added_assigns: Vec::new(),
            added_always: Vec::new(),
        }
    }

    fn positions(&self, name: &str) -> Positions {
        let name = identifier(name);
        let VerilogModule { ports, signals, .. } = &self.inner;
        Positions {
            port: ports.iter().position(|p| identifier(&p.name) == name),
            signal: signals.iter().position(|s| identifier(&s.name) == name),
        }
    }

    /// Index the current declarations once for a batch of ports and wires.
    pub fn declarations(&mut self) -> Declarations<'_> {
        let VerilogModule { ports, signals, .. } = &self.inner;
        let mut names = HashMap::<Box<str>, Positions>::with_capacity(ports.len() + signals.len());
        // Reverse insertion retains the first declaration in each namespace.
        for (i, p) in ports.iter().enumerate().rev() {
            names.entry(identifier(&p.name).into()).or_default().port = Some(i);
        }
        for (i, s) in signals.iter().enumerate().rev() {
            names.entry(identifier(&s.name).into()).or_default().signal = Some(i);
        }
        Declarations {
            module: self,
            names,
        }
    }

    /// Add a port, rejecting duplicates.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let mut pos = self.positions(&port.name);
        self.declare_port(port, &mut pos, false)
    }

    /// Reuse an existing port when its direction and known width agree.
    pub fn require_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let mut pos = self.positions(&port.name);
        self.declare_port(port, &mut pos, true)
    }

    fn declare_port(
        &mut self,
        port: Port,
        position: &mut Positions,
        reuse: bool,
    ) -> Result<(), BuilderError> {
        // An unbounded reg can mark an output's storage without specifying
        // a separate range. A wire or an explicit range fixes a width.
        if let Some(i) = position.signal.filter(|_| reuse) {
            let signal = &self.inner.signals[i];
            if (signal.kind == SignalKind::Wire || signal.width.is_some())
                && self.widths_conflict(port.width.as_ref(), signal.width.as_ref())
            {
                return Err(self.conflict(signal, &port));
            }
        }
        if port.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if let Some(i) = position.port {
            if !reuse {
                return Err(BuilderError::DuplicatePort(port.name));
            }
            let existing = &self.inner.ports[i];
            if existing.direction != port.direction
                || self.widths_conflict(existing.width.as_ref(), port.width.as_ref())
            {
                return Err(self.conflict(existing, &port));
            }
            return Ok(());
        }
        position.port = Some(self.inner.ports.len());
        self.inner.ports.push(port);
        Ok(())
    }

    /// Add a signal, rejecting duplicates.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        let mut pos = self.positions(&signal.name);
        self.declare_signal(signal, &mut pos, false).map(drop)
    }

    /// Reuse a compatible wire and allow the caller to set synthesis attributes.
    pub fn require_wire(
        &mut self,
        name: impl Into<String>,
        bits: u32,
    ) -> Result<&mut Signal, BuilderError> {
        let signal = Signal::new(name, SignalKind::Wire, Width::bits(bits));
        let mut pos = self.positions(&signal.name);
        self.declare_signal(signal, &mut pos, true)
    }

    /// Apply [`Self::require_wire`] in order with one index for this batch.
    /// On error, earlier declarations remain and later requests are skipped.
    pub fn require_wires(&mut self, wires: Vec<(String, u32)>) -> Result<(), BuilderError> {
        if !wires.is_empty() {
            let mut batch = self.declarations();
            for (name, bits) in wires {
                batch.require_wire(name, bits)?;
            }
        }
        Ok(())
    }

    fn declare_signal(
        &mut self,
        signal: Signal,
        position: &mut Positions,
        reuse: bool,
    ) -> Result<&mut Signal, BuilderError> {
        // A port can provide the net directly. Its width is authoritative
        // when emission folds the two declarations into one.
        if let Some(i) = position.port.filter(|_| reuse) {
            let port = &self.inner.ports[i];
            if self.widths_conflict(port.width.as_ref(), signal.width.as_ref()) {
                return Err(self.conflict(port, &signal));
            }
        }
        if signal.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if let Some(index) = position.signal {
            let existing = &self.inner.signals[index];
            if !reuse {
                return Err(BuilderError::DuplicateSignal(signal.name));
            }
            if existing.kind != signal.kind
                || self.widths_conflict(existing.width.as_ref(), signal.width.as_ref())
            {
                return Err(self.conflict(existing, &signal));
            }
            return Ok(&mut self.inner.signals[index]);
        }
        self.inner.signal_syntax.remove(identifier(&signal.name));
        position.signal = Some(self.inner.signals.len());
        Ok(self.inner.signals.push_mut(signal))
    }

    // Opaque HLS bounds are retained. Only a proven difference is a conflict.
    fn widths_conflict(&self, left: Option<&Width>, right: Option<&Width>) -> bool {
        let bits = |width| Width::resolve(width, &self.inner.parameters);
        bits(left).zip(bits(right)).is_some_and(|(l, r)| l != r)
    }

    fn conflict(&self, existing: &impl ToString, required: &impl ToString) -> BuilderError {
        BuilderError::ConflictingDeclaration {
            module: self.inner.name.clone(),
            existing: existing.to_string(),
            required: required.to_string(),
        }
    }

    /// Add a module instance to the body.
    pub fn add_instance(&mut self, instance: ModuleInstance) {
        self.added_instances.push((instance, false));
    }

    /// Add a continuous assign to the body.
    pub fn add_assign(&mut self, assign: ContinuousAssign) {
        self.added_assigns.push(assign);
    }

    /// Drive a complete named signal with a continuous assignment.
    pub fn drive(&mut self, name: impl Into<String>, value: Expr) {
        self.add_assign(ContinuousAssign::new(Expr::ident(name), value));
    }

    /// Add an always block to the body.
    pub fn add_always(&mut self, always: AlwaysBlock) {
        self.added_always.push(always);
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
        let output_ports: BTreeSet<_> = self
            .inner
            .ports
            .iter()
            .filter(|p| p.direction == Direction::Output)
            .map(|p| identifier(&p.name))
            .collect();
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
    /// Check fixed instances against each other and the declared names.
    /// Rename only those explicitly added as private when their name is taken.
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
        let aliases =
            self.instance_aliases()
                .map_err(|name| BuilderError::ConflictingInstance {
                    module: self.inner.name.clone(),
                    name: name.to_owned(),
                })?;
        if let Some(name) = self.declared_in_body() {
            return Err(BuilderError::DeclaredInBody {
                module: self.inner.name.clone(),
                name,
            });
        }
        let mut out = crate::emit::declarations(&self.inner, self.preserve_syntax).to_string();
        let body = self.body_text.trim();
        if !body.is_empty() {
            let _ = writeln!(out, "{body}\n");
        }
        for (i, (inst, _)) in self.added_instances.iter().enumerate() {
            let name = aliases.get(&i).unwrap_or(&inst.instance_name);
            if let Some(attribute) = attribute {
                let _ = write!(out, "(* {attribute} *) ");
            }
            let _ = writeln!(out, "{}", inst.named(name));
        }
        for assign in &self.added_assigns {
            let _ = writeln!(out, "{assign}");
        }
        for always in &self.added_always {
            let _ = writeln!(out, "{always}");
        }

        let _ = writeln!(out, "endmodule //{}", self.inner.name);

        // Later modules and trailing text pass through untouched; only the
        // boundary before this suffix is normalized by the terminator above.
        out.push_str(&self.inner.source()[self.inner.original.declaration.end..]);
        Ok(out)
    }

    // Track only instance names. A fixed owner (None) always wins. Keep
    // the first private owner until a fixed instance or declaration arrives.
    fn instance_aliases(&self) -> Result<HashMap<usize, String>, &str> {
        let mut aliases = HashMap::new();
        if self.added_instances.is_empty() {
            return Ok(aliases);
        }
        let mut owners = HashMap::new();
        let mut moved = Vec::new();
        for (i, (inst, private)) in self.added_instances.iter().enumerate() {
            let name = identifier(&inst.instance_name);
            if *private && owners.contains_key(name) {
                moved.push(i);
            } else if let Some(old) = owners.insert(name, private.then_some(i)) {
                moved.push(old.ok_or(name)?);
            }
        }
        for name in self.inner.declared_names() {
            if let Some(old) = owners.remove(name) {
                moved.push(old.ok_or(name)?);
            }
        }
        if !moved.is_empty() {
            let names = self.inner.declared_names().chain(owners.into_keys());
            let prefix = tapa_ir::port::private_prefix("__tapa_instance_", names);
            for i in moved {
                aliases.insert(i, format!("{prefix}{i}"));
            }
        }
        Ok(aliases)
    }

    /// A name `inner` declares that the body also declares at module scope,
    /// found by parsing the body as a module of its own; its port list is
    /// empty rather than absent, or tree-sitter does not read non-ANSI port
    /// declarations.
    fn declared_in_body(&self) -> Option<String> {
        if self.body_text.trim().is_empty() {
            return None;
        }
        let body = format!("module Body();\n{}\nendmodule\n", self.body_text);
        let body = VerilogModule::parse(&body).ok()?;
        let declared = LazyCell::new(|| self.inner.declared_names().collect::<BTreeSet<_>>());
        let found = body.declared_names().find(|name| declared.contains(name));
        found.map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{Expr, PortArg};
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
        assert!(matches!(mm.add_port(port("ap_clk")), Err(DuplicatePort(_))));
        assert!(matches!(
            mm.add_signal(reg("ap_done")),
            Err(DuplicateSignal(_))
        ));
        assert!(matches!(mm.add_port(port("")), Err(EmptyName)));

        // A fresh port and its storage can coexist. An escaped spelling
        // of either must still find the first declaration in the batch.
        let mut batch = mm.declarations();
        assert!(matches!(batch.add_signal(reg("")), Err(EmptyName)));
        batch.add_port(port("flag")).unwrap();
        batch.add_signal(reg(r"\flag ")).unwrap();
        assert!(matches!(
            batch.add_port(port(r"\flag")),
            Err(DuplicatePort(_))
        ));
        assert!(matches!(
            batch.add_signal(reg("flag")),
            Err(DuplicateSignal(_))
        ));
        batch.require_port(port("flag")).unwrap();
        batch.require_wire("flag", 1).unwrap_err();
    }

    #[test]
    fn generated_wiring_preserves_compatible_hls_ranges_and_rejects_truncation() {
        let source = r"module Top #(parameter W=32)(input [0:0] \flag , output [W-1:0] data);
                      wire [W-1:0] addr; wire [2*W-1:0] opaque; reg busy; endmodule";
        let mut mm = mutable(source);
        let before = mm.emit().unwrap();
        mm.require_port(Port::new("flag", Direction::Input, None))
            .unwrap();
        mm.require_port(Port::new("data", Direction::Output, Width::bits(32)))
            .unwrap();
        mm.require_wire("addr", 32).unwrap();
        mm.require_wire("opaque", 64).unwrap();
        mm.require_port(Port::new(r"\data ", Direction::Output, Width::bits(32)))
            .unwrap();
        mm.require_wire(r"\addr", 32).unwrap();
        for conflict in [
            mm.require_wire("addr", 64).unwrap_err(),
            mm.require_wire("busy", 1).unwrap_err(),
            mm.require_wire("data", 1).unwrap_err(),
            mm.require_wire(r"\data", 1).unwrap_err(),
            mm.require_port(Port::new("addr", Direction::Input, None))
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
        let wire = |bits| ("fifo".to_owned(), bits);
        mm.require_wires(vec![wire(32), wire(32)]).unwrap();
        mm.require_wire("fifo", 32).unwrap().name = "old".to_owned();
        let conflict = mm
            .require_wires(vec![wire(16), wire(32), ("late".into(), 1)])
            .unwrap_err();
        assert!(matches!(
            conflict,
            BuilderError::ConflictingDeclaration { .. }
        ));
        single.require_wire("old", 32).unwrap();
        single.require_wire("fifo", 16).unwrap();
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
        ];
        for header in [
            format!("({input}, {regs}, {});", others.join(", ")),
            format!("(i,q,r,s,t,u,v); {input}; {regs}; {};", others.join("; ")),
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
        }
    }

    #[test]
    fn separate_logic_storage_keeps_non_ansi_port_declarations() {
        let body = "logic [3:0] q = -1, r = 0; var logic [3:0] s; always @* s = q >>> 1;";
        let edit = mutable(&format!(
            "module Stage(q,r,s); output signed [3:0] q,r; output [3:0] s; {body} endmodule"
        ));
        assert!(edit.inner.signals.is_empty());
        let rtl = edit.emit().unwrap();
        assert!(
            rtl.contains("output signed [3:0] q;\noutput signed [3:0] r;\noutput [3:0] s;"),
            "{rtl}"
        );
        assert!(rtl.contains(body), "{rtl}");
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
        let lo = edit.require_wire("lo", 4).unwrap();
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
        mm.add_assign(ContinuousAssign::new(Expr::ident("tmp"), Expr::ident("i")));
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
        let module = VerilogModule::parse("module Generated();\nendmodule").unwrap();
        let mut mm = MutableModule::from_parsed(module);
        mm.add_port(Port::new("child_ap_start", Direction::Output, None))
            .unwrap();
        mm.add_signal(Signal::new("child_ap_start", Reg, None))
            .unwrap();
        let emitted = mm.emit().unwrap();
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
        mm.add_signal(Signal::new("\\out.q", Reg, None))
            .expect("port-shadowing reg");
        mm.add_instance(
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
                port.bit_width_with_parameters(&reparsed.parameters),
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
        module.add_signal(Signal::new("q", Reg, None)).unwrap();
        module.add_instance(ModuleInstance::new("Child", "child"));
        module.emit().expect("an output can own its backing reg");
        for name in ["clk", "q", "COUNT", "data", "child"] {
            let mut duplicate = module.clone();
            duplicate.add_instance(ModuleInstance::new("Child", format!("\\{name}")));
            let error = duplicate.emit().unwrap_err();
            assert!(
                matches!(&error, BuilderError::ConflictingInstance { name: found, .. } if found == name),
                "expected an instance conflict for {name}, got {error}"
            );
        }
    }
}
