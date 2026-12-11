//! Tree-sitter helpers for Verilog parsing.
//!
//! Provides CST-based extraction for module headers, port declarations,
//! and parameter declarations.

use std::collections::HashSet;
use std::sync::LazyLock;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor};

use crate::error::ParseError;
use crate::expression::tokenize_expression;
use crate::param::Parameter;
use crate::port::{Direction, Port, Width};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

pub(super) fn sv_language() -> Language {
    tree_sitter_systemverilog::LANGUAGE.into()
}

pub(super) fn sv_parser() -> Parser {
    let mut p = Parser::new();
    p.set_language(&sv_language())
        .expect("systemverilog grammar loads");
    p
}

static DECLARATIONS: LazyLock<Query> = LazyLock::new(|| {
    Query::new(
        &sv_language(),
        "[(port_declaration) (parameter_declaration)] @declaration",
    )
    .expect("declaration query parses")
});

// ── Text helpers ────────────────────────────────────────────────────

pub(super) fn text_of<'a>(node: Node<'a>, src: &'a [u8]) -> &'a str {
    std::str::from_utf8(&src[node.byte_range()]).unwrap_or("")
}

/// A node's children, without the cursor tree-sitter's `children` needs.
pub(super) fn children_of(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count()).map(move |i| node.child(i).unwrap())
}

fn first_node<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    if node.kind() == kind {
        return Some(node);
    }
    children_of(node).find_map(|child| first_node(child, kind))
}

fn extract_width(node: Node, src: &[u8]) -> Option<Width> {
    let dimension = first_node(node, "packed_dimension")?;
    let range = children_of(dimension).find(|child| child.kind() == "constant_range")?;
    let mut bounds = children_of(range)
        .filter(|child| child.kind() == "constant_expression")
        .map(|child| tokenize_expression(text_of(child, src)));
    Some(Width {
        msb: bounds.next()?,
        lsb: bounds.next()?,
    })
}

// ── Declaration extraction ─────────────────────────────────────────

/// Only immediate identifier children declare names. References in
/// dimensions and initializers belong to their own expression nodes.
fn identifiers<'a>(node: Node<'a>, src: &'a [u8]) -> impl Iterator<Item = String> + 'a {
    children_of(node)
        .filter(|child| matches!(child.kind(), "simple_identifier" | "escaped_identifier"))
        .map(move |child| text_of(child, src).to_owned())
}

/// Extract ports from a `port_declaration` node (body port, non-ANSI).
fn extract_ports_from_node(node: Node, src: &[u8]) -> Vec<Port> {
    let mut ports = Vec::new();
    for declaration in children_of(node) {
        let direction = match declaration.kind() {
            "input_declaration" => Direction::Input,
            "output_declaration" => Direction::Output,
            "inout_declaration" => Direction::Inout,
            _ => continue,
        };
        let mut width = None;
        for child in children_of(declaration) {
            match child.kind() {
                "net_port_type" | "variable_port_type" | "data_type_or_implicit" => {
                    width = extract_width(child, src);
                }
                "list_of_port_identifiers" | "list_of_variable_port_identifiers" => {
                    ports.extend(identifiers(child, src).map(|name| Port {
                        name,
                        direction,
                        width: width.clone(),
                    }));
                }
                _ => {}
            }
        }
    }
    ports
}

/// Extract ports from an `ansi_port_declaration` node (header port, ANSI).
/// Inherits `direction` and `width` from the previous port when the current
/// port has no explicit type specification, matching Verilog semantics.
fn extract_ansi_port(
    node: Node,
    src: &[u8],
    last_dir: &mut Direction,
    last_width: &mut Option<Width>,
) -> Option<Port> {
    let mut name = None;
    for child in children_of(node) {
        match child.kind() {
            "net_port_header" | "variable_port_header" => {
                if let Some(dir) = children_of(child).find(|c| c.kind() == "port_direction") {
                    *last_dir = parse_direction(text_of(dir, src).trim());
                }
                *last_width = extract_width(child, src);
            }
            "port_direction" => {
                *last_dir = parse_direction(text_of(child, src).trim());
                *last_width = None;
            }
            "port_identifier" | "simple_identifier" | "escaped_identifier" => {
                name = Some(text_of(child, src).to_owned());
            }
            _ => {}
        }
    }
    Some(Port {
        name: name?,
        direction: *last_dir,
        width: last_width.clone(),
    })
}

fn parse_direction(text: &str) -> Direction {
    match text {
        "output" => Direction::Output,
        "inout" => Direction::Inout,
        _ => Direction::Input,
    }
}

// ── Parameter extraction ────────────────────────────────────────────

fn extract_parameters_from_node(node: Node, src: &[u8]) -> Vec<Parameter> {
    let width = children_of(node)
        .filter(|child| matches!(child.kind(), "data_type_or_implicit" | "data_type"))
        .find_map(|child| extract_width(child, src));
    children_of(node)
        .filter(|child| child.kind() == "list_of_param_assignments")
        .flat_map(children_of)
        .filter(|child| child.kind() == "param_assignment")
        .filter_map(|assignment| {
            let name = identifiers(assignment, src).next()?;
            let value = children_of(assignment)
                .find(|child| child.kind() == "constant_param_expression")?;
            Some(Parameter {
                name,
                default: tokenize_expression(text_of(value, src)),
                width: width.clone(),
            })
        })
        .collect()
}

// ── Error detection ────────────────────────────────────────────────

/// Error recovery may swallow a malformed declaration. Only port and
/// parameter errors are fatal here. Procedural bodies stay opaque.
fn interface_issue(node: Node, src: &[u8]) -> Option<&'static str> {
    if !node.has_error() {
        return None;
    }
    if node.is_error() {
        let text = text_of(node, src).trim_start();
        if text.starts_with("parameter") {
            return Some("malformed parameter");
        }
        if text.starts_with("input") || text.starts_with("output") || text.starts_with("inout") {
            return Some("malformed port declaration");
        }
        return None;
    }
    children_of(node).find_map(|child| interface_issue(child, src))
}

// ── Signal extraction ───────────────────────────────────────────────

/// Whether a module-level declaration node is a wire/reg signal
/// declaration: only declarations whose text begins with `wire` or
/// `reg` are signals; `logic`/`integer`/procedural-local declarations
/// are not.
pub(super) fn signal_kind_of(node: Node, src: &[u8]) -> Option<SignalKind> {
    if !matches!(node.kind(), "net_declaration" | "data_declaration") {
        return None;
    }
    let text = text_of(node, src).trim_start();
    if text.starts_with("wire") {
        Some(SignalKind::Wire)
    } else if text.starts_with("reg") {
        Some(SignalKind::Reg)
    } else {
        None
    }
}

/// Declared identifier of each declarator in a wire/reg declaration,
/// e.g. `[a, b, c]` for `wire [3:0] a, b = f(), c [0:1];`.
fn declarator_names(node: Node, src: &[u8]) -> Vec<String> {
    let list_kind = if node.kind() == "net_declaration" {
        "list_of_net_decl_assignments"
    } else {
        "list_of_variable_decl_assignments"
    };
    children_of(node)
        .filter(|child| child.kind() == list_kind)
        .flat_map(children_of)
        .filter(|child| {
            matches!(
                child.kind(),
                "net_decl_assignment" | "variable_decl_assignment"
            )
        })
        .filter_map(|assignment| identifiers(assignment, src).next())
        .collect()
}

/// `ParseFailed` for a malformed wire/reg declaration node.
fn malformed_signal(module: &str, node: Node, src: &[u8]) -> ParseError {
    let line = text_of(node, src).trim_start().lines().next().unwrap_or("");
    ParseError::ParseFailed {
        module: module.to_owned(),
        message: format!("malformed signal declaration: {line}"),
    }
}

/// Extract signals from a wire/reg declaration, rejecting malformed
/// declarations.
fn extract_signals(node: Node, src: &[u8], module: &str) -> Result<Vec<Signal>, ParseError> {
    let Some(kind) = signal_kind_of(node, src) else {
        return Ok(Vec::new());
    };
    if node.has_error() {
        return Err(malformed_signal(module, node, src));
    }
    let names = declarator_names(node, src);
    if names.is_empty() {
        return Err(malformed_signal(module, node, src));
    }
    let width = extract_width(node, src);
    Ok(names
        .into_iter()
        .map(|name| Signal {
            name,
            kind,
            width: width.clone(),
            attribute: None,
        })
        .collect())
}

// ── Module body walk ────────────────────────────────────────────────

/// Walk the direct children of the target `module_declaration`,
/// collecting top-level signal declarations.
///
/// Scope discipline: nested modules, generate regions, procedural
/// blocks, functions, and tasks are never descended into, so their
/// local declarations never leak into `signals`.
fn walk_module_body(
    mod_node: Node,
    header_node: Node,
    src: &[u8],
    module: &str,
) -> Result<Vec<Signal>, ParseError> {
    fn visit(
        node: Node,
        src: &[u8],
        module: &str,
        out: &mut Vec<Signal>,
    ) -> Result<(), ParseError> {
        match node.kind() {
            // Unwrap one grouping level.
            "module_item" => {
                for child in children_of(node) {
                    visit(child, src, module, out)?;
                }
            }
            "net_declaration" | "data_declaration" => {
                out.append(&mut extract_signals(node, src, module)?);
            }
            // Malformed signals that broke the decl node entirely.
            "ERROR" => {
                let trimmed = text_of(node, src).trim_start();
                if trimmed.starts_with("wire") || trimmed.starts_with("reg") {
                    return Err(malformed_signal(module, node, src));
                }
            }
            _ => {}
        }
        Ok(())
    }

    let mut signals = Vec::new();
    for child in children_of(mod_node) {
        if child.id() == header_node.id() {
            continue;
        }
        visit(child, src, module, &mut signals)?;
    }
    Ok(signals)
}

// ── Module location & preamble trivia ───────────────────────────────

/// First `module_declaration` in document order, anywhere in the tree.
pub(super) fn find_first_module(root: Node) -> Option<Node> {
    first_node(root, "module_declaration")
}

pub(super) fn module_header(module: Node) -> Option<Node> {
    module.child_by_field_name("header").or_else(|| {
        children_of(module)
            .find(|node| matches!(node.kind(), "module_nonansi_header" | "module_ansi_header"))
    })
}

/// Whether a node sitting before the module is trivia the module scan
/// may skip: comments, attributes, and compiler directives. Any other
/// leading token rejects the parse.
fn is_preamble_trivia(node: Node, src: &[u8]) -> bool {
    let text = text_of(node, src).trim_start();
    matches!(
        node.kind(),
        "one_line_comment" | "block_comment" | "attribute_instance"
    ) || text.starts_with('`')
        || (node.kind() == "ERROR" && text.starts_with("(*"))
}

/// Name from a header too broken for tree-sitter to recover a
/// `module_declaration`: the first non-trivia node must begin with the
/// `module` keyword.
fn broken_header_name<'a>(root: Node<'a>, src: &'a [u8]) -> Option<&'a str> {
    let first = children_of(root).find(|node| !is_preamble_trivia(*node, src))?;
    let rest = text_of(first, src).trim_start().strip_prefix("module")?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    rest.split_whitespace()
        .next()
        .map(|name| name.trim_end_matches('('))
}

/// An ANSI header declares its ports. A non-ANSI header lists names
/// whose declarations follow in the module body.
fn header_ports(header: Node, src: &[u8]) -> (Vec<Port>, Vec<String>) {
    let mut ports = Vec::new();
    let mut names = Vec::new();
    for list in children_of(header) {
        match list.kind() {
            "list_of_port_declarations" => {
                let mut direction = Direction::Input;
                let mut width = None;
                ports.extend(
                    children_of(list)
                        .filter(|node| node.kind() == "ansi_port_declaration")
                        .filter_map(|node| {
                            extract_ansi_port(node, src, &mut direction, &mut width)
                        }),
                );
            }
            "list_of_ports" => {
                names.extend(
                    children_of(list)
                        .filter(|node| node.kind() == "port")
                        .flat_map(|node| identifiers(node, src)),
                );
            }
            _ => {}
        }
    }
    (ports, names)
}

fn parse_failure(name: Option<&str>, message: impl Into<String>) -> ParseError {
    ParseError::ParseFailed {
        module: name.unwrap_or("<unknown>").into(),
        message: message.into(),
    }
}

/// Parse a TAPA-generated Verilog module, extracting all interface elements.
pub fn parse_module(source: &str) -> Result<VerilogModule, ParseError> {
    const BAD_HEADER: &str = "module header: tree-sitter failed to extract header";
    let src = source.as_bytes();
    let tree = sv_parser()
        .parse(src, None)
        .ok_or(ParseError::NoModuleFound)?;
    let root = tree.root_node();
    let Some(module) = find_first_module(root) else {
        return Err(match broken_header_name(root, src) {
            Some(name) => parse_failure(Some(name), BAD_HEADER),
            None => ParseError::NoModuleFound,
        });
    };
    if children_of(root)
        .take_while(|child| child.end_byte() <= module.start_byte())
        .any(|child| !is_preamble_trivia(child, src))
    {
        return Err(ParseError::NoModuleFound);
    }

    // Even a broken header may leave a module name for diagnostics.
    let header = module_header(module);
    let name = children_of(header.unwrap_or(module))
        .find(|node| node.kind() == "simple_identifier")
        .map(|node| text_of(node, src));
    if let Some(message) = interface_issue(root, src) {
        return Err(parse_failure(name, message));
    }
    let (Some(header), Some(name)) = (header, name) else {
        return Err(parse_failure(name, BAD_HEADER));
    };

    let (mut ports, header_names) = header_ports(header, src);
    let mut parameters = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut declarations = cursor.matches(&DECLARATIONS, module, src);
    while let Some(found) = declarations.next() {
        let node = found.captures()[0].node;
        if node.kind() == "port_declaration" {
            ports.extend(extract_ports_from_node(node, src));
        } else {
            parameters.extend(extract_parameters_from_node(node, src));
        }
    }
    let signals = walk_module_body(module, header, src, name)?;
    if !header_names.is_empty() {
        let declared: HashSet<_> = ports.iter().map(|port| port.name.as_str()).collect();
        if let Some(missing) = header_names.iter().find(|p| !declared.contains(p.as_str())) {
            return Err(parse_failure(
                Some(name),
                format!("port `{missing}` listed in header but has no declaration"),
            ));
        }
    }

    Ok(VerilogModule {
        name: name.into(),
        parameters,
        ports,
        signals,
        source: source.to_owned(),
    })
}
