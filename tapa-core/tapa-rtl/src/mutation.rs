//! Hybrid mutation API for `VerilogModule`.
//!
//! Preserves the parsed interface (ports, signals, params) as
//! structured AST while keeping the module body as raw text. Supports
//! adding/removing ports, signals, instances, and logic by manipulating
//! both the structured interface and the raw body text.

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
    /// New module instances to append to the body.
    added_instances: Vec<ModuleInstance>,
    /// New continuous assigns to append.
    added_assigns: Vec<ContinuousAssign>,
    /// New always blocks to append.
    added_always: Vec<AlwaysBlock>,
}

/// A port and a signal can share a name. Keep the first of each kind.
#[derive(Clone, Copy, Default)]
struct Positions {
    port: Option<usize>,
    signal: Option<usize>,
}

/// An append-only view of one module's declarations. Borrowing the module
/// exclusively prevents renames or removals from invalidating the index.
pub struct Declarations<'a> {
    module: &'a mut MutableModule,
    names: HashMap<String, Positions>,
}

impl Declarations<'_> {
    /// Whether an existing or newly declared port owns this Verilog identifier.
    pub fn has_port(&self, name: &str) -> bool {
        self.names
            .get(identifier(name))
            .is_some_and(|p| p.port.is_some())
    }

    /// Declare a fresh port, rejecting duplicate interface entries.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let key = identifier(&port.name).to_owned();
        let slot = &mut self.names.entry(key).or_default().port;
        self.module.add_port_at(port, slot)
    }

    /// Declare a fresh wire or register, rejecting duplicate storage.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        let key = identifier(&signal.name).to_owned();
        let slot = &mut self.names.entry(key).or_default().signal;
        self.module.add_signal_at(signal, slot)
    }

    /// Require a compatible port in the current interface.
    pub fn require_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let key = identifier(&port.name).to_owned();
        let position = self.names.entry(key).or_default();
        let index = self.module.inner.ports.len();
        self.module.port_at(port, *position)?;
        position.port.get_or_insert(index);
        Ok(())
    }

    /// Require a compatible wire in the current interface.
    pub fn require_wire(&mut self, name: impl Into<String>, bits: u32) -> Result<(), BuilderError> {
        let name = name.into();
        let position = self.names.entry(identifier(&name).to_owned()).or_default();
        let index = self.module.inner.signals.len();
        self.module.wire_at(name, bits, *position)?;
        position.signal.get_or_insert(index);
        Ok(())
    }

    /// Drive a net without ending the declaration batch.
    pub fn drive(&mut self, name: impl Into<String>, value: Expr) {
        self.module.drive(name, value);
    }

    /// Append an instance without ending the declaration batch.
    pub fn add_instance(&mut self, instance: ModuleInstance) {
        self.module.add_instance(instance);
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
    /// Only the editable body is copied. Later modules and trailing text
    /// are emitted directly from the original source.
    pub fn from_parsed(module: VerilogModule) -> Self {
        Self {
            body_text: module.source()[module.original.body.clone()].to_owned(),
            ..Self::from_interface(module)
        }
    }

    /// Start with the parsed declarations and an empty body. Replacing the
    /// first module's logic leaves later modules and trailing text intact.
    pub fn from_interface(module: VerilogModule) -> Self {
        Self {
            body_text: String::new(),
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
        let mut names = HashMap::<String, Positions>::with_capacity(
            self.inner.ports.len() + self.inner.signals.len(),
        );
        // Reverse insertion retains the first declaration in each namespace.
        for (i, port) in self.inner.ports.iter().enumerate().rev() {
            let key = identifier(&port.name).to_owned();
            names.entry(key).or_default().port = Some(i);
        }
        for (i, signal) in self.inner.signals.iter().enumerate().rev() {
            let key = identifier(&signal.name).to_owned();
            names.entry(key).or_default().signal = Some(i);
        }
        Declarations {
            module: self,
            names,
        }
    }

    /// Add a port, rejecting duplicates.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let mut pos = self.positions(&port.name);
        self.add_port_at(port, &mut pos.port)
    }

    fn add_port_at(&mut self, port: Port, index: &mut Option<usize>) -> Result<(), BuilderError> {
        if port.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if index.is_some() {
            return Err(BuilderError::DuplicatePort(port.name));
        }
        *index = Some(self.inner.ports.len());
        self.inner.ports.push(port);
        Ok(())
    }

    /// Reuse an existing port when its direction and known width agree.
    pub fn require_port(&mut self, port: Port) -> Result<(), BuilderError> {
        let position = self.positions(&port.name);
        self.port_at(port, position)
    }

    fn port_at(&mut self, port: Port, position: Positions) -> Result<(), BuilderError> {
        // An unbounded reg can mark an output's storage without specifying
        // a separate range. A wire or an explicit range fixes a width.
        if let Some(i) = position.signal {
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
            let existing = &self.inner.ports[i];
            if existing.direction != port.direction
                || self.widths_conflict(existing.width.as_ref(), port.width.as_ref())
            {
                return Err(self.conflict(existing, &port));
            }
            return Ok(());
        }
        self.inner.ports.push(port);
        Ok(())
    }

    /// Add a signal, rejecting duplicates.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        let mut pos = self.positions(&signal.name);
        self.add_signal_at(signal, &mut pos.signal)
    }

    fn add_signal_at(
        &mut self,
        signal: Signal,
        index: &mut Option<usize>,
    ) -> Result<(), BuilderError> {
        if signal.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if index.is_some() {
            return Err(BuilderError::DuplicateSignal(signal.name));
        }
        *index = Some(self.inner.signals.len());
        self.inner.signals.push(signal);
        Ok(())
    }

    /// Reuse a compatible wire and allow the caller to set synthesis attributes.
    pub fn require_wire(
        &mut self,
        name: impl Into<String>,
        bits: u32,
    ) -> Result<&mut Signal, BuilderError> {
        let name = name.into();
        let position = self.positions(&name);
        self.wire_at(name, bits, position)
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

    fn wire_at(
        &mut self,
        name: String,
        bits: u32,
        position: Positions,
    ) -> Result<&mut Signal, BuilderError> {
        let signal = Signal::new(name, SignalKind::Wire, Width::bits(bits));
        // A port can provide the net directly. Its width is authoritative
        // when emission folds the two declarations into one.
        if let Some(i) = position.port {
            let port = &self.inner.ports[i];
            if self.widths_conflict(port.width.as_ref(), signal.width.as_ref()) {
                return Err(self.conflict(port, &signal));
            }
        }
        if signal.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        let index = position.signal.unwrap_or(self.inner.signals.len());
        if let Some(existing) = self.inner.signals.get(index) {
            if existing.kind != signal.kind
                || self.widths_conflict(existing.width.as_ref(), signal.width.as_ref())
            {
                return Err(self.conflict(existing, &signal));
            }
        } else {
            self.inner.signals.push(signal);
        }
        Ok(&mut self.inner.signals[index])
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
        self.added_instances.push(instance);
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
        self.inner.ports.retain(|p| identifier(&p.name) != name);
    }

    /// Drop stale port-named reg declarations for output ports.
    ///
    /// Upper-task instrumentation replaces the original HLS body with
    /// child/FSM wiring. Output ports that were regs in the removed body
    /// are then driven by continuous assignments or submodule outputs and
    /// must be emitted as nets.
    pub fn demote_output_port_regs_to_wires(&mut self) {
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
            .retain(|p| !p.name.starts_with("ap_ST_fsm_"));
        if let Some(cleaned) = crate::parser::clean_hls_body(&self.body_text) {
            self.body_text = cleaned;
        }
    }

    /// Emit the complete module as Verilog text.
    ///
    /// Check added instances against each other and the declared names.
    /// Reject preserved module-scope declarations emitted a second time.
    pub fn emit(&self) -> Result<String, BuilderError> {
        if let Some(name) = self.instance_conflict() {
            return Err(BuilderError::ConflictingInstance {
                module: self.inner.name.clone(),
                name: name.to_owned(),
            });
        }
        if let Some(name) = self.declared_in_body() {
            return Err(BuilderError::DeclaredInBody {
                module: self.inner.name.clone(),
                name,
            });
        }
        let mut out = crate::emit::declarations(&self.inner).to_string();
        let body = self.body_text.trim();
        if !body.is_empty() {
            let _ = writeln!(out, "{body}\n");
        }
        for inst in &self.added_instances {
            let _ = writeln!(out, "{inst}");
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
        out.push_str(&self.inner.source()[self.inner.original.tail_start..]);
        Ok(out)
    }

    // Ports and their backing storage can share a name. Instances cannot.
    // Index only new instances, even for a large retained HLS header.
    fn instance_conflict(&self) -> Option<&str> {
        if self.added_instances.is_empty() {
            return None;
        }
        let mut instances = BTreeSet::new();
        for instance in &self.added_instances {
            let name = identifier(&instance.instance_name);
            if !instances.insert(name) {
                return Some(name);
            }
        }
        self.inner
            .declared_names()
            .find(|name| instances.contains(name))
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
        let declared: BTreeSet<_> = self.inner.declared_names().collect();
        let found = body.declared_names().find(|name| declared.contains(name));
        found.map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{Expr, PortArg};
    use crate::port::Width;
    use crate::signal::SignalKind::{Reg, Wire};

    fn parse_fixture(name: &str) -> VerilogModule {
        let path = format!("{}/../testdata/rtl/{name}", env!("CARGO_MANIFEST_DIR"));
        let source =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
        VerilogModule::parse(&source).unwrap_or_else(|e| panic!("failed to parse {path}: {e}"))
    }

    #[test]
    fn mutable_module_preserves_interface() {
        let module = parse_fixture("LowerLevelTask.v");
        assert!(!module.ports.is_empty(), "should have ports");
        let mm = MutableModule::from_parsed(module);
        assert!(!mm.inner.ports.is_empty());
        assert!(!mm.body_text.is_empty(), "should have body text");
    }

    #[test]
    fn fresh_declarations_reject_duplicates_in_both_namespaces() {
        use BuilderError::{DuplicatePort, DuplicateSignal, EmptyName};
        let mut mm = MutableModule::from_parsed(parse_fixture("LowerLevelTask.v"));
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
        let mut mm = MutableModule::from_parsed(VerilogModule::parse(source).unwrap());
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
    fn emit_produces_valid_module() {
        let module = parse_fixture("LowerLevelTask.v");
        let mm = MutableModule::from_parsed(module);
        let emitted = mm.emit().unwrap();
        assert!(emitted.contains("module LowerLevelTask"), "got:\n{emitted}");
        assert!(emitted.contains("endmodule"), "got:\n{emitted}");
        assert!(emitted.contains("ap_clk"), "should contain port ap_clk");
    }

    #[test]
    fn emit_preserves_instances_before_procedural_body() {
        let source = "
module HasAdapter (
    ap_clk,
    out
);
input ap_clk;
output out;
wire internal;

adapter #(
    .WIDTH(1))
adapter_U(
    .I(ap_clk),
    .O(internal)
);

always @(*) begin
end

assign out = internal;
endmodule
";
        let module = VerilogModule::parse(source).unwrap();
        let mm = MutableModule::from_parsed(module);
        let emitted = mm.emit().unwrap();
        assert!(
            emitted.contains("adapter_U"),
            "body extraction must not drop instances closed by a bare `);`:\n{emitted}"
        );
        assert!(
            emitted.contains("assign out = internal;"),
            "body after the instance should also be preserved:\n{emitted}"
        );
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
        let module = VerilogModule::parse(source).unwrap();
        let mm = MutableModule::from_parsed(module);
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
        let module = VerilogModule::parse(source).unwrap();
        let mm = MutableModule::from_parsed(module);

        assert!(
            !mm.body_text.contains("reg[3:0] out;"),
            "compact reg declarations are part of the declaration block, not the body"
        );
        assert!(
            !mm.body_text.contains("wire[3:0] tmp;"),
            "compact wire declarations are part of the declaration block, not the body"
        );
        assert!(
            mm.body_text.contains("assign tmp = out;"),
            "non-declaration body statements must still be preserved"
        );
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
            let module = VerilogModule::parse(source).unwrap();
            let mm = MutableModule::from_parsed(module);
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

    /// A `localparam` is not an interface parameter, and a Verilog-2001
    /// `#(...)` header cannot hold one, so the leading declarations end at
    /// it and it stays in the body where the source wrote it.
    #[test]
    fn emit_keeps_a_leading_localparam_in_the_body() {
        let source = "module LeadLocal(input a, output o);\nwire w;\nlocalparam L = 1;\n\
                      assign o = a;\nendmodule\n";
        let emitted = MutableModule::from_parsed(VerilogModule::parse(source).unwrap())
            .emit()
            .unwrap();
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
            let mut mm = MutableModule::from_parsed(VerilogModule::parse(source).unwrap());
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
        let emitted = MutableModule::from_parsed(VerilogModule::parse(scoped).unwrap())
            .emit()
            .unwrap();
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
        let source = format!(
            "module First(input i, output o);\n\
             wire tmp;\n\
             assign o = i; // endmodule inside a body comment\n\
             initial $display(\"endmodule inside a string\");\n\
             endmodule\n\
             {tail}"
        );
        let module = VerilogModule::parse(&source).unwrap();
        let mut mm = MutableModule::from_parsed(module);
        mm.add_assign(ContinuousAssign::new(Expr::ident("tmp"), Expr::ident("i")));
        let emitted = mm.emit().unwrap();

        let endmodule_line = emitted
            .lines()
            .position(|line| line.starts_with("endmodule"))
            .expect("first module has a terminator");
        let added_line = emitted
            .lines()
            .position(|line| line.contains("assign tmp = i;"))
            .expect("added assign emitted");
        assert!(
            added_line < endmodule_line,
            "added statements must stay inside the first module:\n{emitted}"
        );
        assert!(
            !mm.body_text.contains("module Second"),
            "later modules belong to the trailing text, not the body:\n{}",
            mm.body_text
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
        let source = "
module Upper (
    out_read
);
output out_read;
reg out_read;
endmodule
";
        let module = VerilogModule::parse(source).unwrap();
        let mut mm = MutableModule::from_parsed(module);
        mm.demote_output_port_regs_to_wires();

        let emitted = mm.emit().unwrap();
        assert!(
            emitted.contains("output wire out_read"),
            "demoted output should be emitted as a net:\n{emitted}"
        );
        assert!(
            !emitted.contains("output reg out_read"),
            "stale output reg should not remain:\n{emitted}"
        );
    }

    #[test]
    fn emit_with_additions() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.add_port(Port::new("new_port", Direction::Output, None))
            .unwrap();
        mm.add_signal(Signal::new("new_wire", Wire, None)).unwrap();
        mm.add_instance(
            ModuleInstance::new("sub_mod", "sub_inst")
                .with_ports(vec![PortArg::new("clk", Expr::ident("ap_clk"))]),
        );
        mm.add_assign(ContinuousAssign::new(
            Expr::ident("new_wire"),
            Expr::ident("ap_clk"),
        ));

        let emitted = mm.emit().unwrap();
        assert!(emitted.contains("new_port"), "should contain added port");
        assert!(
            emitted.contains("wire new_wire;"),
            "should contain added signal"
        );
        assert!(
            emitted.contains("sub_mod sub_inst"),
            "should contain added instance"
        );
        assert!(
            emitted.contains("assign new_wire = ap_clk;"),
            "should contain added assign"
        );
    }

    #[test]
    fn cleanup_removes_hls_artifacts() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.cleanup_hls_artifacts();
        assert!(!mm.body_text.contains("ap_ST_fsm_state1_blk"));
        assert!(!mm.body_text.contains("always"));
        assert!(mm.body_text.contains("assign istream_peek_read = 1'b0;"));
    }

    #[test]
    fn cleanup_respects_module_items_and_independent_assignments() {
        let source = r#"module DUT(output ap_idle, output data, output ready);
wire data_blk_count, ap_CS_fsmuser, gmem_blk_n_AR, ap_CS_fsm_pp0_stage0;
initial begin
    if (1) begin $display("end"); end
end
hls_regslice_both instance_name (
    .clk(1'b0)
);
assign ap_idle = 1, data = data_blk_count; assign ready = ap_CS_fsmuser;
user u(.ap_rst_n_inv(data));
initial begin_call(); // ap_rst_n_inv
endmodule"#;
        let mut mm = MutableModule::from_parsed(VerilogModule::parse(source).unwrap());
        mm.cleanup_hls_artifacts();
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
    fn remove_port_excludes_from_declaration() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.remove_port("ostreams_peek");
        let emitted = mm.emit().unwrap();
        // Port should not appear in the port declaration list
        // (it may still appear in body text as raw assign references)
        let decl_section = emitted.split(");").next().unwrap_or("");
        assert!(
            !decl_section.contains("ostreams_peek"),
            "removed port should not appear in port declaration section"
        );
    }

    #[test]
    fn emit_then_reparse() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.add_port(Port::new("test_out", Direction::Output, None))
            .unwrap();
        mm.add_signal(Signal::new("test_wire", Wire, None)).unwrap();

        let emitted = mm.emit().unwrap();
        let reparsed = VerilogModule::parse(&emitted);
        assert!(
            reparsed.is_ok(),
            "emitted module should reparse successfully, error: {:?}\nemitted:\n{emitted}",
            reparsed.err()
        );
        let reparsed = reparsed.unwrap();
        assert!(
            reparsed.find_port("test_out").is_some(),
            "should find added port"
        );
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
        let mut module = MutableModule::from_parsed(VerilogModule::parse(source).unwrap());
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

    #[test]
    fn upper_level_task_parse_and_emit() {
        let module = parse_fixture("UpperLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.add_port(Port::new("extra_out", Direction::Output, None))
            .unwrap();
        let emitted = mm.emit().unwrap();
        let reparsed = VerilogModule::parse(&emitted);
        assert!(
            reparsed.is_ok(),
            "UpperLevelTask emit should reparse, error: {:?}\nemitted:\n{emitted}",
            reparsed.err()
        );
    }

    #[test]
    fn cleanup_removes_fsm_params_and_signals() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.cleanup_hls_artifacts();
        // FSM parameter should be removed
        assert!(
            !mm.inner
                .parameters
                .iter()
                .any(|p| p.name.starts_with("ap_ST_fsm")),
            "FSM parameters should be removed by cleanup"
        );
        // _blk signal should be removed
        assert!(
            !mm.inner.signals.iter().any(|s| s.name.contains("_blk")),
            "_blk signals should be removed by cleanup"
        );
        // ap_CS_fsm* should be removed
        assert!(
            !mm.inner
                .signals
                .iter()
                .any(|s| s.name.starts_with("ap_CS_fsm")),
            "ap_CS_fsm signals should be removed by cleanup"
        );
        // Body should not contain initial blocks
        assert!(
            !mm.body_text.contains("initial begin"),
            "initial blocks should be removed"
        );
    }

    /// Regression for a `vadd_xo` seed failure: Vivado's HDL
    /// Parser rejected the native top-level RTL because parameters
    /// like `C_S_AXI_CONTROL_ADDR_WIDTH` were emitted *after* the
    /// port list used them. `emit()` must now hoist every parameter
    /// into a `#(parameter ...)` header block before the port list,
    /// and the resulting module must still re-parse cleanly.
    #[test]
    fn emit_hoists_parameters_into_header_before_ports() {
        use crate::expression::tokenize_expression;
        use crate::param::Parameter;

        let module = parse_fixture("UpperLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.inner.parameters.push(Parameter {
            name: "C_S_AXI_CONTROL_ADDR_WIDTH".to_string(),
            default: tokenize_expression("6"),
            width: None,
        });
        mm.add_port(Port::new(
            "s_axi_control_AWADDR",
            Direction::Input,
            Some(Width::new("C_S_AXI_CONTROL_ADDR_WIDTH-1", "0")),
        ))
        .unwrap();

        let emitted = mm.emit().unwrap();
        let header_idx = emitted.find("module ").expect("module keyword present");
        let param_idx = emitted
            .find("parameter C_S_AXI_CONTROL_ADDR_WIDTH")
            .expect("parameter must be emitted");
        let port_idx = emitted
            .find("s_axi_control_AWADDR")
            .expect("port using parameter must be emitted");
        assert!(
            param_idx > header_idx && param_idx < port_idx,
            "parameter must appear between `module` and the port that \
             references it; got param={param_idx} port={port_idx}:\n{emitted}",
        );
        assert!(
            emitted.contains("#("),
            "parameters must live in the ANSI `#(...)` header block:\n{emitted}",
        );

        // Round-trip: the emitted module must still re-parse cleanly.
        let reparsed = VerilogModule::parse(&emitted);
        assert!(
            reparsed.is_ok(),
            "hoisted-parameter emit must reparse, error: {:?}\nemitted:\n{emitted}",
            reparsed.err(),
        );
    }

    #[test]
    fn cleanup_then_emit_then_reparse() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.cleanup_hls_artifacts();
        mm.add_port(Port::new("new_sig", Direction::Output, None))
            .unwrap();
        mm.add_signal(Signal::new("added_wire", Wire, None))
            .unwrap();
        let emitted = mm.emit().unwrap();
        let reparsed = VerilogModule::parse(&emitted);
        assert!(
            reparsed.is_ok(),
            "cleanup + mutate + emit should reparse, error: {:?}\nemitted:\n{emitted}",
            reparsed.err()
        );
        let reparsed = reparsed.unwrap();
        assert!(reparsed.find_port("new_sig").is_some());
        assert!(reparsed.signals.iter().any(|s| s.name == "added_wire"));
    }
}
