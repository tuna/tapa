//! Top-level `VerilogModule` type aggregating parsed interface elements.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use tapa_protocol::PortDir;

use crate::error::ParseError;
use crate::param::Parameter;
use crate::parser;
use crate::port::{Direction, Port};
use crate::signal::{Signal, SignalKind};

/// A parsed Verilog module interface.
///
/// Contains all interface elements extracted from a TAPA-generated
/// Verilog module: ports, parameters, signals, and the raw source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerilogModule {
    pub name: String,
    /// Logical stream lanes and their synthesized FIFO groups, when reported.
    pub fifos: Arc<tapa_ir::port::HlsFifos>,
    /// Scalar and async memory pins from the same optional report.
    pub leaf_ports: Option<Arc<tapa_ir::port::HlsLeafPorts>>,
    /// Ports in the header's connection order, with direction and width.
    pub ports: Vec<Port>,
    /// Module parameters with defaults.
    pub parameters: Vec<Parameter>,
    /// Signal declarations (wire/reg).
    pub signals: Vec<Signal>,
    /// Port qualifiers, dimensions and initializers. A separate backing
    /// declaration is still allowed and determines the final storage.
    pub(crate) port_syntax: BTreeMap<Box<str>, SignalSyntax>,
    /// Qualified leading declarations carry their syntax. A `None` entry
    /// marks port storage that stays verbatim in the raw body.
    pub(crate) signal_syntax: BTreeMap<Box<str>, Option<SignalSyntax>>,
    pub(crate) original: Arc<OriginalSource>,
}

/// Source boundaries and driver proofs come from the original syntax tree
/// and stay shared across clones and interface edits.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OriginalSource {
    pub(crate) text: Box<str>,
    pub(crate) body: Range<usize>,
    // Replace this span on emission, retaining helpers on either side.
    pub(crate) declaration: Range<usize>,
    pub(crate) zero_driven: BTreeSet<String>,
}

/// Source around the editable first packed dimension and identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignalSyntax {
    /// Absent on an implicitly typed port, which can have separate storage.
    pub(crate) kind: Option<SignalKind>,
    pub(crate) prefix: Range<usize>,
    pub(crate) after_width: Range<usize>,
    pub(crate) suffix: Range<usize>,
}

/// The port-name convention belongs to the schema, so that `tapa-codegen`,
/// `tapa pack` and `frt-cosim` cannot drift apart on it. Re-exported here
/// because RTL identifiers are where it gets applied.
pub use tapa_ir::port::{sanitize_array_name, sanitize_identifier_name};

/// Declaration identity of one Verilog identifier. Escaping adds a leading
/// backslash and terminating whitespace, neither of which belongs to the name.
#[must_use]
pub fn identifier(name: &str) -> &str {
    name.strip_prefix('\\').map_or(name, str::trim_ascii_end)
}

/// The HLS outputs driven by the replacement task controller.
#[must_use]
pub fn is_handshake_output(name: &str) -> bool {
    use tapa_protocol::{HANDSHAKE, HANDSHAKE_START};
    let name = identifier(name);
    name != HANDSHAKE_START && HANDSHAKE.contains(&name)
}

impl VerilogModule {
    /// Parse a Verilog module from source text, extracting ports,
    /// parameters, and body signal declarations.
    pub fn parse(source: &str) -> Result<Self, ParseError> {
        parser::parse_module(source, None)
    }

    /// Prefer the named module in a file of helpers. Preserve the surrounding
    /// source on emission. If absent, parse the first module as usual.
    pub fn parse_top(source: &str, name: &str) -> Result<Self, ParseError> {
        parser::parse_module(source, Some(name))
    }

    /// The original Verilog source, including later modules and trailing text.
    /// Parse a new source to replace it, or use [`crate::mutation::MutableModule`]
    /// to edit the interface and body while preserving the remaining source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.original.text
    }

    /// Backing declarations of the ports in this module. Storage kept
    /// in the original body has no editable signal kind.
    pub(crate) fn port_storage(&self, preserve: bool) -> HashMap<&str, Option<SignalKind>> {
        let mut storage = HashMap::new();
        if !self.signals.is_empty() || (preserve && !self.signal_syntax.is_empty()) {
            storage.extend(self.ports.iter().map(|p| (identifier(&p.name), None)));
            for signal in &self.signals {
                if let Some(kind) = storage.get_mut(identifier(&signal.name)) {
                    *kind = Some(signal.kind);
                }
            }
        }
        storage.retain(|&name, kind| {
            kind.is_some() || (preserve && matches!(self.signal_syntax.get(name), Some(None)))
        });
        storage
    }

    /// Names driven by plain module-scope zero assignments in the original
    /// source. Conditional, procedural, delayed, or ambiguous drivers and
    /// malformed bodies are not proof.
    pub fn unconditionally_zero_driven_names(&self) -> &BTreeSet<String> {
        &self.original.zero_driven
    }

    /// Names occupied by ports, parameters and signals, without Verilog
    /// escape markers. A port and its storage may share the same name.
    pub fn declared_names(&self) -> impl Iterator<Item = &str> {
        self.ports
            .iter()
            .map(|p| p.name.as_str())
            .chain(self.parameters.iter().map(|p| p.name.as_str()))
            .chain(self.signals.iter().map(|s| s.name.as_str()))
            .map(identifier)
    }

    /// A scalar can have the slave's usual AWVALID spelling. When
    /// declared as data, require the matching ready output as evidence.
    #[must_use]
    pub fn has_control_s_axi(&self, task: Option<&tapa_ir::Task>) -> bool {
        let pin = |name| self.ports.iter().find(|p| identifier(&p.name) == name);
        let valid = "s_axi_control_AWVALID";
        pin(valid).is_some()
            && (task
                .and_then(|task| task.port(valid))
                .is_none_or(|p| !p.cat.is_scalar())
                || pin("s_axi_control_AWREADY").is_some_and(|p| p.direction == Direction::Output))
    }

    /// Claim scalar and FIFO aliases in source declaration order.
    pub fn hls_pins<'a>(&'a self, task: Option<&'a tapa_ir::Task>) -> tapa_protocol::HlsPins<'a> {
        if let Some(inputs) = &self.leaf_ports {
            return tapa_protocol::HlsPins::from_report(
                &inputs.scalars,
                &inputs.memories,
                self.reported_pins(),
            );
        }
        let leaf = task.is_some_and(|t| t.level == tapa_ir::TaskLevel::Lower);
        let parameters = task
            .into_iter()
            .flat_map(|task| &task.ports)
            .filter_map(|port| {
                let memory = leaf && port.cat == tapa_ir::ArgCategory::Mmap;
                (memory || port.cat.is_scalar()).then_some((port.name.as_str(), memory))
            });
        self.hls_pins_for(task, parameters)
    }

    fn reported_pins(&self) -> impl Iterator<Item = (String, PortDir, bool)> + '_ {
        self.fifos
            .values()
            .flat_map(|fifo| tapa_protocol::fifo_pins(&fifo.primary, &fifo.peek, fifo.writes))
    }

    /// Bind a projected HLS signature to the declared physical pins.
    pub fn hls_pins_for<'a>(
        &'a self,
        task: Option<&'a tapa_ir::Task>,
        parameters: impl Iterator<Item = (&'a str, bool)> + Clone,
    ) -> tapa_protocol::HlsPins<'a> {
        let control = self.has_control_s_axi(task);
        let ports = self
            .ports
            .iter()
            .map(|pin| {
                let dir = match pin.direction {
                    Direction::Input => Some(PortDir::Input),
                    Direction::Output => Some(PortDir::Output),
                    Direction::Inout => None,
                };
                (identifier(&pin.name), dir)
            })
            .filter(|(name, _)| !control || !tapa_protocol::is_control_pin(name));
        // Vitis moves the top's scalar inputs behind its AXI-Lite slave.
        // The shell retains those exact names as internal wires.
        let wires = control
            .then_some(&self.signals)
            .into_iter()
            .flatten()
            .filter(|signal| signal.kind == crate::signal::SignalKind::Wire)
            .map(|signal| (identifier(&signal.name), Some(PortDir::Input)));
        let declarations = std::cell::LazyCell::new(|| task.map(tapa_ir::Task::ordered_ports));
        tapa_protocol::HlsPins::with_fifos(
            parameters,
            ports.chain(wires),
            |name, index, writes| {
                let find = declarations.as_ref()?;
                let (order, port) = stream_declaration(find, name, index)?;
                (port.cat.is_stream() && port.cat.is_output_stream() == writes).then_some(order)
            },
            self.reported_pins(),
        )
    }

    /// Find a port by exact name.
    pub fn find_port(&self, name: &str) -> Option<&Port> {
        self.ports.iter().find(|p| p.name == name)
    }

    /// Find a port by prefix and suffix.
    pub fn find_port_by_affixes(&self, prefix: &str, suffix: &str) -> Option<&Port> {
        self.ports
            .iter()
            .find(|p| p.name.starts_with(prefix) && p.name.ends_with(suffix))
    }

    /// Resolve a FIFO pin in HLS infix order, allowing a one-channel
    /// array to omit its index.
    pub fn get_port_of(&self, fifo: &str, suffix: &str) -> Option<&Port> {
        resolve_stream_port(fifo, false, |base| {
            self.find_port(&format!("{base}{suffix}"))
        })
    }
}

/// Resolve primary or peek pins using only names available to the stream.
/// HLS may put the index on either side of `_peek`.
pub fn resolve_stream_port<'a>(
    fifo: &str,
    peek: bool,
    find: impl Fn(&str) -> Option<&'a Port>,
) -> Option<&'a Port> {
    tapa_protocol::fifo_names(
        &tapa_ir::port::rtl_array_name(fifo),
        tapa_ir::port::array_parts(fifo),
        peek,
    )
    .find_map(|base| find(&base))
}

/// A declared FIFO prefix can identify a primary stream or its peek interface.
/// A primary declaration wins over an apparent peek alias.
#[must_use]
pub fn stream_is_peek(task: &tapa_ir::Task, stem: &str, writes: bool) -> Option<bool> {
    classify_stream(&|name| task.port(name), stem, writes)
}

fn classify_stream<'a>(
    find: &impl Fn(&str) -> Option<&'a tapa_ir::Port>,
    stem: &str,
    writes: bool,
) -> Option<bool> {
    tapa_protocol::fifo_is_peek(stem, writes, |name, index| {
        stream_declaration(find, name, index)
            .is_some_and(|port| port.cat.is_stream() && port.cat.is_output_stream() == writes)
    })
}

fn stream_declaration<T>(find: impl Fn(&str) -> T, name: &str, index: Option<&str>) -> T {
    match index {
        Some(index) => find(&format!("{name}[{index}]")),
        None => find(name),
    }
}

/// Match a top input's peek pins in either HLS index order.
#[must_use]
pub fn is_input_peek_port(
    task: &tapa_ir::Task,
    pin: &str,
    pins: &tapa_protocol::HlsPins<'_>,
) -> bool {
    is_input_peek_port_with(|name| task.port(name), pin, pins)
}

/// Match a top input's peek pins using a shared port lookup.
pub fn is_input_peek_port_with<'a>(
    find: impl Fn(&str) -> Option<&'a tapa_ir::Port>,
    pin: &str,
    pins: &tapa_protocol::HlsPins<'_>,
) -> bool {
    let pin = identifier(pin);
    if let Some(peek) = pins.reported_peek(pin) {
        return peek;
    }
    tapa_protocol::ISTREAM_PORTS
        .iter()
        .find_map(|port| pin.strip_suffix(port.suffix))
        .is_some_and(|stem| {
            !pins.is_scalar(pin)
                && find(pin).is_none_or(|port| port.cat.is_scalar())
                && match pins.peek(stem) {
                    None => false,
                    Some(peek) if peek != pins.fifo(stem) => peek == stem,
                    Some(_) => classify_stream(&find, pins.logical_fifo(stem), false) == Some(true),
                }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(ports: &str) -> VerilogModule {
        VerilogModule::parse(&format!("module m({ports}); endmodule")).unwrap()
    }

    #[test]
    fn only_singleton_arrays_can_omit_the_index_from_peek() {
        let m = module("input foo_peek_dout");
        let peek =
            |name| resolve_stream_port(name, true, |base| m.find_port(&format!("{base}_dout")));
        assert!(peek("foo[0]").is_some());
        for other in ["foo[3]", "foo[bar]", "foo[0]_tail"] {
            assert!(peek(other).is_none());
        }
    }

    #[test]
    fn sanitize_array_name_is_reexported_from_the_schema() {
        // Behavior is pinned in `tapa_ir::port`; this only guards the
        // re-export that keeps this crate's callers working.
        assert_eq!(sanitize_array_name("foo[3]"), "foo_3");
    }

    #[test]
    fn sanitize_identifier_name_replaces_invalid_chars() {
        assert_eq!(sanitize_identifier_name("Module1Func#1"), "Module1Func_1");
        assert_eq!(sanitize_identifier_name("foo[3]"), "foo_3");
        assert_eq!(sanitize_identifier_name("1foo"), "_1foo");
    }

    #[test]
    fn get_port_of_resolves_hls_infixes_and_array_channels() {
        let pins=module("output qs_24_Network_s_dout, a_q_VecAdd_s_dout, a_q_VecAdd_s_din, x_s_dout, input other");
        for (name, suffix, expected) in [
            ("qs[24]_Network", "_dout", "qs_24_Network_s_dout"),
            ("a_q_VecAdd", "_dout", "a_q_VecAdd_s_dout"),
            ("a_q_VecAdd", "_din", "a_q_VecAdd_s_din"),
            ("x[0]", "_dout", "x_s_dout"),
        ] {
            assert_eq!(
                pins.get_port_of(name, suffix).unwrap().name,
                expected,
                "{name}{suffix}"
            );
        }
        for name in ["x[1]", "missing"] {
            assert_eq!(pins.get_port_of(name, "_dout"), None, "{name}");
        }
    }

    #[test]
    fn get_port_of_prefers_v_infix_and_accepts_plain_fallback() {
        for (ports, expected) in [
            ("input x_dout, x_s_dout, x_r_dout, x_V_dout", "x_V_dout"),
            ("input x_dout", "x_dout"),
        ] {
            assert_eq!(
                module(ports).get_port_of("x", "_dout").unwrap().name,
                expected
            );
        }
    }

    #[test]
    fn escaped_or_implicit_drivers_keep_a_zero_assigned_pin_live() {
        for driver in [r"assign \active = live;", "provider inst(.*);"] {
            let source = format!(
                "module M(input live, output wor active); assign active = 1'b0; {driver} endmodule"
            );
            let module = VerilogModule::parse(&source).unwrap();
            assert!(!module
                .unconditionally_zero_driven_names()
                .contains("active"));
        }
    }

    #[test]
    fn supply_and_weak_drivers_do_not_disable_neighboring_zero_proofs() {
        for header in [
            r"(output supply1 a, \b , output tri1 pulled, output plain);",
            r"(a,b,pulled,plain); output supply1 a, \b ; output tri1 pulled; output plain;",
            r"(a,b,pulled,plain); output a,b,plain; supply1 a, \b ; output tri1 pulled;",
        ] {
            let source = format!(
                "module M{header}
                 assign a = 0, b = 0, plain = 0;
                 assign (weak0, weak1) pulled = 0;
                 endmodule"
            );
            let module = VerilogModule::parse(&source).unwrap();
            assert_eq!(
                module.unconditionally_zero_driven_names(),
                &BTreeSet::from(["plain".to_owned()]),
                "{source}"
            );
        }
    }

    #[test]
    fn nested_expressions_fit_a_small_stack() {
        let zero = format!("{}1'b0{}", "(".repeat(256), ")".repeat(256));
        let source = format!(
            "module M(output p); wire w = {zero}; assign p = {zero}; child inst(.data({zero})); endmodule"
        );
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let module = VerilogModule::parse(&source).unwrap();
                assert!(module.unconditionally_zero_driven_names().contains("p"));
                crate::mutation::MutableModule::from_parsed(module).cleanup_hls_artifacts();
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn zero_driver_query_requires_literal_full_width_module_assignments() {
        let source = "module Drivers(output [1:0] plain, sliced, ambiguous, delayed, connected);\n\
                      assign plain = (2'b0_0);\n\
                      assign sliced[0] = 1'b0;\n\
                      assign ambiguous = '0;\n\
                      assign ambiguous[0] = live;\n\
                      assign #1 delayed = 2'b0;\n\
                      assign connected = 2'b0;\n\
                      child inst(.activity(connected));\n\
                      endmodule";
        let module = VerilogModule::parse(source).unwrap();
        assert_eq!(
            module.unconditionally_zero_driven_names(),
            &BTreeSet::from(["plain".to_owned()]),
            "partial writes and competing or delayed drivers are not proof"
        );
    }
}
