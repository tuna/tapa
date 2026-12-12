//! Hybrid mutation API for `VerilogModule`.
//!
//! Preserves the parsed interface (ports, signals, params) as
//! structured AST while keeping the module body as raw text. Supports
//! adding/removing ports, signals, instances, and logic by manipulating
//! both the structured interface and the raw body text.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use regex::Regex;
use std::sync::LazyLock;

use crate::builder::{AlwaysBlock, ContinuousAssign, ModuleInstance};
use crate::error::BuilderError;
use crate::expression::expression_source;
use crate::port::{Direction, Port, Width};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

/// Regex patterns for cleanup: HLS-generated artifacts to remove.
static REGSLICE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^.*_regslice_both\b.*$\n?").unwrap());
static AP_BLOCK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?m)^.*{}\d+_blk\b.*$\n?",
        tapa_protocol::HLS_FSM_STATE_PREFIX
    ))
    .unwrap()
});
/// Remove HLS FSM parameter declarations.
static FSM_PARAM_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?m)^.*{}\d+\b.*$\n?",
        tapa_protocol::HLS_FSM_STATE_PREFIX
    ))
    .unwrap()
});
/// Remove FSM current/next-state declarations and assignments.
static CS_NS_FSM_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?m)^.*\b(?:{}|{})\b.*$\n?",
        tapa_protocol::HLS_FSM_CS,
        tapa_protocol::HLS_FSM_NS
    ))
    .unwrap()
});
/// Remove initial blocks (power-on initialization).
static INITIAL_BLOCK_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?ms)^initial begin\n.*?end\n?").unwrap());
/// Remove clock-enable register declarations.
static AP_CE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?m)^.*\b{}\b.*$\n?", tapa_protocol::HLS_CE_REG)).unwrap()
});
/// Remove HLS-internal inverted-reset declarations and assignments.
static RST_INV_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?m)^.*\b{}\b.*$\n?", tapa_protocol::HLS_RST_INV)).unwrap()
});
/// Remove placeholder top-level handshake assigns from the HLS wrapper.
static AP_HANDSHAKE_ASSIGN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?m)^\s*assign\s+(?:{}|{}|{})\s*=.*;\s*\n?",
        tapa_protocol::HANDSHAKE_DONE,
        tapa_protocol::HANDSHAKE_READY,
        tapa_protocol::HANDSHAKE_IDLE,
    ))
    .unwrap()
});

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

impl MutableModule {
    /// Create a mutable module from a parsed `VerilogModule`.
    ///
    /// Only the editable body is copied. Later modules and trailing text
    /// are emitted directly from the original source.
    pub fn from_parsed(module: VerilogModule) -> Self {
        Self {
            body_text: module.source()[module.original.body.clone()].to_owned(),
            inner: module,
            added_instances: Vec::new(),
            added_assigns: Vec::new(),
            added_always: Vec::new(),
        }
    }

    /// Add a port, rejecting duplicates.
    pub fn add_port(&mut self, port: Port) -> Result<(), BuilderError> {
        if port.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if self.inner.find_port(&port.name).is_some() {
            return Err(BuilderError::DuplicatePort(port.name));
        }
        self.inner.ports.push(port);
        Ok(())
    }

    /// Add a signal, rejecting duplicates.
    pub fn add_signal(&mut self, signal: Signal) -> Result<(), BuilderError> {
        if signal.name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if self.inner.signals.iter().any(|s| s.name == signal.name) {
            return Err(BuilderError::DuplicateSignal(signal.name));
        }
        self.inner.signals.push(signal);
        Ok(())
    }

    /// Add a module instance to the body.
    pub fn add_instance(&mut self, instance: ModuleInstance) {
        self.added_instances.push(instance);
    }

    /// Add a continuous assign to the body.
    pub fn add_assign(&mut self, assign: ContinuousAssign) {
        self.added_assigns.push(assign);
    }

    /// Add an always block to the body.
    pub fn add_always(&mut self, always: AlwaysBlock) {
        self.added_always.push(always);
    }

    /// Mark a port for removal by name.
    pub fn remove_port(&mut self, name: &str) {
        self.inner.ports.retain(|p| p.name != name);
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
            .map(|p| p.name.as_str())
            .collect();
        self.inner
            .signals
            .retain(|s| !(s.kind == SignalKind::Reg && output_ports.contains(s.name.as_str())));
    }

    /// Clean up HLS-generated artifacts from the body text:
    /// - Remove `_regslice_both` instances
    /// - Remove `ap_ST_fsm_stateN_blk` signals
    /// - Remove FSM parameter declarations (`ap_ST_fsm_stateN`)
    /// - Remove `ap_CS_fsm` / `ap_NS_fsm` declarations and assignments
    /// - Remove `initial begin` blocks (power-on initialization)
    /// - Remove `ap_ce_reg` declarations
    /// - Remove HLS-internal inverted-reset declarations and assignments
    /// - Remove placeholder `ap_done`/`ap_ready`/`ap_idle` handshake assigns
    pub fn cleanup_hls_artifacts(&mut self) {
        // Remove FSM-related signals from the parsed interface
        self.inner.signals.retain(|s| {
            !s.name.starts_with(tapa_protocol::HLS_FSM_CS)
                && !s.name.starts_with(tapa_protocol::HLS_FSM_NS)
                && !s.name.starts_with("ap_ST_fsm")
                && !s.name.contains("_blk")
                && s.name != tapa_protocol::HLS_CE_REG
                && s.name != tapa_protocol::HLS_RST_INV
        });

        // Remove FSM-related parameters
        self.inner
            .parameters
            .retain(|p| !p.name.starts_with("ap_ST_fsm"));

        if self.body_text.is_empty() {
            return;
        }
        // Use Cow to avoid allocation when pattern has no matches
        for pattern in [
            &*REGSLICE_PATTERN,
            &*AP_BLOCK_PATTERN,
            &*FSM_PARAM_PATTERN,
            &*CS_NS_FSM_PATTERN,
            &*INITIAL_BLOCK_PATTERN,
            &*AP_CE_PATTERN,
            &*RST_INV_PATTERN,
            &*AP_HANDSHAKE_ASSIGN_PATTERN,
        ] {
            let result = pattern.replace_all(&self.body_text, "");
            if let std::borrow::Cow::Owned(s) = result {
                self.body_text = s;
            }
        }
    }

    /// Emit the complete module as Verilog text.
    ///
    /// Rejects a preserved body that declares at module scope a port,
    /// parameter, or wire/reg also in `inner` (one after the first
    /// statement or `localparam`, or inside `` `ifdef ``), which the output
    /// would declare twice.
    pub fn emit(&self) -> Result<String, BuilderError> {
        if let Some(name) = self.declared_in_body() {
            return Err(BuilderError::DeclaredInBody {
                module: self.inner.name.clone(),
                name,
            });
        }
        let mut out = String::new();

        // Module declaration — emit parameters in the `#(parameter ...)`
        // header block BEFORE the port list so port widths that reference
        // a parameter (e.g. `[C_S_AXI_CONTROL_ADDR_WIDTH-1:0]`) are
        // resolvable at parse time. Vivado's HDL Parser rejects modules
        // that emit parameters inside the body after the port list.
        if self.inner.parameters.is_empty() {
            let _ = writeln!(out, "module {} (", self.inner.name);
        } else {
            let _ = writeln!(out, "module {} #(", self.inner.name);
            for (i, param) in self.inner.parameters.iter().enumerate() {
                let _ = write!(out, "  parameter ");
                if let Some(w) = &param.width {
                    let _ = write!(out, "{w} ");
                }
                let _ = write!(out, "{}", param.name);
                if !param.default.is_empty() {
                    let default_str = expression_source(&param.default);
                    let _ = write!(out, " = {default_str}");
                }
                let comma = if i + 1 < self.inner.parameters.len() {
                    ","
                } else {
                    ""
                };
                let _ = writeln!(out, "{comma}");
            }
            let _ = writeln!(out, ") (");
        }

        // Ports and signals added through `add_port`/`add_signal` live on
        // `inner` already, so emission reads the parsed lists directly.
        let signal_kinds: BTreeMap<_, _> = self
            .inner
            .signals
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        let port_names: BTreeSet<_> = self.inner.ports.iter().map(|p| p.name.as_str()).collect();

        for (i, port) in self.inner.ports.iter().enumerate() {
            let comma = if i + 1 < self.inner.ports.len() {
                ","
            } else {
                ""
            };
            if port.direction == Direction::Output
                && signal_kinds.get(port.name.as_str()) == Some(&SignalKind::Reg)
            {
                let _ = write!(out, "  output reg");
                if let Some(w) = &port.width {
                    let _ = write!(out, " {w}");
                }
                let _ = writeln!(out, " {}{comma}", crate::emit::Ident(&port.name));
            } else {
                let _ = writeln!(out, "  {port}{comma}");
            }
        }
        let _ = writeln!(out, ");");
        let _ = writeln!(out);

        // Signals (skipping any that shadow a port name).
        for sig in &self.inner.signals {
            if !port_names.contains(sig.name.as_str()) {
                let _ = writeln!(out, "{sig}");
            }
        }
        let _ = writeln!(out);

        // Original body text (may have been cleaned up)
        if !self.body_text.trim().is_empty() {
            let _ = writeln!(out, "{}", self.body_text.trim());
            let _ = writeln!(out);
        }

        // Added instances
        for inst in &self.added_instances {
            let _ = writeln!(out, "{inst}");
        }

        // Added assigns
        for assign in &self.added_assigns {
            let _ = writeln!(out, "{assign}");
        }

        // Added always blocks
        for always in &self.added_always {
            let _ = writeln!(out, "{always}");
        }

        let _ = writeln!(out, "endmodule //{}", self.inner.name);

        // Later modules and trailing text pass through untouched; only the
        // boundary before this suffix is normalized by the terminator above.
        out.push_str(&self.inner.source()[self.inner.original.tail_start..]);
        Ok(out)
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
        let declared: BTreeSet<_> = declared_names(&self.inner).collect();
        let found = declared_names(&body).find(|name| declared.contains(name));
        found.map(str::to_owned)
    }
}

/// The ports, parameters, and wire/reg signals a parsed module declares.
fn declared_names(module: &VerilogModule) -> impl Iterator<Item = &str> + '_ {
    let ports = module.ports.iter().map(|p| p.name.as_str());
    let parameters = module.parameters.iter().map(|p| p.name.as_str());
    let signals = module.signals.iter().map(|s| s.name.as_str());
    ports.chain(parameters).chain(signals)
}

/// Helper to create a simple 1-bit port.
pub fn simple_port(name: impl Into<String>, direction: Direction) -> Port {
    Port {
        name: name.into(),
        direction,
        width: None,
    }
}

/// The tokenized `[msb:lsb]` width the `wide_*` constructors share.
fn wide_width(msb: &str, lsb: &str) -> Width {
    use crate::expression::tokenize_expression;
    Width {
        msb: tokenize_expression(msb),
        lsb: tokenize_expression(lsb),
    }
}

/// Helper to create a port with width.
pub fn wide_port(name: impl Into<String>, direction: Direction, msb: &str, lsb: &str) -> Port {
    Port {
        name: name.into(),
        direction,
        width: Some(wide_width(msb, lsb)),
    }
}

/// Helper to create a simple 1-bit wire.
pub fn wire(name: impl Into<String>) -> Signal {
    Signal {
        name: name.into(),
        kind: SignalKind::Wire,
        width: None,
        attribute: None,
    }
}

/// Helper to create a simple 1-bit reg.
pub fn reg(name: impl Into<String>) -> Signal {
    Signal {
        name: name.into(),
        kind: SignalKind::Reg,
        width: None,
        attribute: None,
    }
}

/// Helper to create a wide wire.
pub fn wide_wire(name: impl Into<String>, msb: &str, lsb: &str) -> Signal {
    Signal {
        name: name.into(),
        kind: SignalKind::Wire,
        width: Some(wide_width(msb, lsb)),
        attribute: None,
    }
}

/// Helper to create a wide reg.
pub fn wide_reg(name: impl Into<String>, msb: &str, lsb: &str) -> Signal {
    Signal {
        name: name.into(),
        kind: SignalKind::Reg,
        width: Some(wide_width(msb, lsb)),
        attribute: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{Expr, PortArg};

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
    fn add_port_rejects_duplicate() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        let result = mm.add_port(simple_port("ap_clk", Direction::Input));
        assert!(
            matches!(result, Err(BuilderError::DuplicatePort(_))),
            "should reject duplicate port, got: {result:?}"
        );
    }

    #[test]
    fn add_port_rejects_empty_name() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        let result = mm.add_port(simple_port("", Direction::Input));
        assert!(
            matches!(result, Err(BuilderError::EmptyName)),
            "should reject empty name"
        );
    }

    #[test]
    fn add_signal_rejects_duplicate() {
        let module = parse_fixture("LowerLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        // ap_done is already a signal in LowerLevelTask.v
        let result = mm.add_signal(reg("ap_done"));
        assert!(
            matches!(result, Err(BuilderError::DuplicateSignal(_))),
            "should reject duplicate signal, got: {result:?}"
        );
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
reg ap_done;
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
            !emitted.contains("\nreg ap_done;"),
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
        mm.add_port(simple_port("child_ap_start", Direction::Output))
            .unwrap();
        mm.add_signal(reg("child_ap_start")).unwrap();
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
        mm.add_port(simple_port("new_port", Direction::Output))
            .unwrap();
        mm.add_signal(wire("new_wire")).unwrap();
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
        let had_blk = mm.body_text.contains("ap_ST_fsm_state1_blk");
        mm.cleanup_hls_artifacts();
        if had_blk {
            assert!(
                !mm.body_text.contains("ap_ST_fsm_state1_blk"),
                "cleanup should remove _blk signals"
            );
        }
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
        mm.add_port(simple_port("test_out", Direction::Output))
            .unwrap();
        mm.add_signal(wire("test_wire")).unwrap();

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
module Escaped #(parameter \\W = 4, parameter \\W-1 = 8) (
  range,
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
        mm.add_signal(reg("\\out.q")).expect("port-shadowing reg");
        mm.add_instance(
            ModuleInstance::new("Child", "\\child[0]")
                .with_ports(vec![PortArg::new("\\in[0]", Expr::ident("\\w[1]"))]),
        );
        let emitted = mm.emit().unwrap();
        let reparsed = VerilogModule::parse(&emitted)
            .unwrap_or_else(|error| panic!("{error}\nemitted:\n{emitted}"));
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
    fn upper_level_task_parse_and_emit() {
        let module = parse_fixture("UpperLevelTask.v");
        let mut mm = MutableModule::from_parsed(module);
        mm.add_port(simple_port("extra_out", Direction::Output))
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
        mm.add_port(wide_port(
            "s_axi_control_AWADDR",
            Direction::Input,
            "C_S_AXI_CONTROL_ADDR_WIDTH-1",
            "0",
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
        mm.add_port(simple_port("new_sig", Direction::Output))
            .unwrap();
        mm.add_signal(wire("added_wire")).unwrap();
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
