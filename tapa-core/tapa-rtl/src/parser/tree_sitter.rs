//! Tree-sitter helpers for Verilog parsing.
//!
//! Provides CST-based extraction for module headers, port declarations,
//! and parameter declarations.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, LazyLock};

use tree_sitter::{Language, Node, Parser};

use crate::error::ParseError;
use crate::expression::tokenize_expression;
use crate::module::{identifier, OriginalSource};
use crate::param::Parameter;
use crate::port::{Direction, Port, Width};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

static LANGUAGE: LazyLock<Language> = LazyLock::new(|| tree_sitter_systemverilog::LANGUAGE.into());

pub(super) fn sv_parser() -> Parser {
    let mut p = Parser::new();
    p.set_language(&LANGUAGE)
        .expect("systemverilog grammar loads");
    p
}

/// Escape literal tokens, including contextual keywords, in instance
/// position. A leading dollar would denote a system task or function.
pub fn requires_instance_escape(name: &str) -> bool {
    name.starts_with('$') || is_literal_token(name)
}

pub fn is_literal_token(name: &str) -> bool {
    static TOKENS: LazyLock<BTreeSet<&str>> = LazyLock::new(|| {
        let count = u16::try_from(LANGUAGE.node_kind_count()).expect("tree-sitter symbol count");
        (0..count)
            .filter(|&id| LANGUAGE.node_kind_is_visible(id) && !LANGUAGE.node_kind_is_named(id))
            .filter_map(|id| LANGUAGE.node_kind_for_id(id))
            .collect()
    });
    TOKENS.contains(name)
}

// ── Text helpers ────────────────────────────────────────────────────

pub(super) fn text_of<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    std::str::from_utf8(&src[node.byte_range()]).unwrap_or("")
}

/// A node's children, without the cursor tree-sitter's `children` needs.
pub(super) fn children_of(node: Node<'_>) -> impl DoubleEndedIterator<Item = Node<'_>> {
    (0..node.child_count()).map(move |i| node.child(i).unwrap())
}

/// Preorder walk, pruning at scope boundaries chosen by the caller. Defer
/// expansion until the next item so finding a module need not scan its body.
pub(super) fn walk<'t>(
    mut node: Node<'t>,
    descend: impl Fn(Node<'t>, Node<'t>) -> bool,
) -> impl Iterator<Item = Node<'t>> {
    let mut pending = Vec::new();
    std::iter::once(node).chain(std::iter::from_fn(move || {
        for child in children_of(node).rev() {
            if descend(node, child) {
                pending.push(child);
            }
        }
        node = pending.pop()?;
        Some(node)
    }))
}

fn first_node<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    walk(node, |_, _| true).find(|node| node.kind() == kind)
}

fn extract_width(node: Node, src: &[u8]) -> Option<Width> {
    let dimension = first_node(node, "packed_dimension")?;
    let range = children_of(dimension).find(|child| child.kind() == "constant_range")?;
    let mut bounds = children_of(range)
        .filter(|child| child.kind() == "constant_expression")
        .map(|child| text_of(child, src));
    Some(Width::new(bounds.next()?, bounds.next()?))
}

// ── Declaration extraction ─────────────────────────────────────────

/// Only immediate identifier children declare names. References in
/// dimensions and initializers belong to their own expression nodes.
fn identifiers<'a>(node: Node<'a>, src: &'a [u8]) -> impl Iterator<Item = &'a str> + 'a {
    children_of(node)
        .filter(|child| matches!(child.kind(), "simple_identifier" | "escaped_identifier"))
        .map(move |child| text_of(child, src))
}

/// A supply-strength one overrides even a plain zero assignment. Refine
/// the proof while the parser still owns the source and its net types.
fn supply_high(module: &mut VerilogModule, name: &str) {
    Arc::get_mut(&mut module.original)
        .expect("unshared during parsing")
        .zero_driven
        .remove(identifier(name));
}

/// Both port syntaxes carry a direction and type across comma-separated
/// names. Stop at each type or identifier so references in dimensions and
/// initializers cannot introduce ports.
fn extract_ports(node: Node, src: &[u8], module: &mut VerilogModule) {
    let fields = walk(node, |parent, child| match parent.kind() {
        "list_of_port_declarations" => child.kind() == "ansi_port_declaration",
        "port_declaration" => matches!(
            child.kind(),
            "input_declaration" | "output_declaration" | "inout_declaration"
        ),
        "input_declaration"
        | "output_declaration"
        | "inout_declaration"
        | "ansi_port_declaration"
        | "net_port_header"
        | "variable_port_header"
        | "list_of_port_identifiers"
        | "list_of_variable_port_identifiers" => true,
        _ => false,
    });
    let mut direction = Direction::Input;
    let mut width = None;
    let mut storage = "";
    for field in fields {
        match field.kind() {
            "input" | "output" | "inout" | "port_direction" => {
                direction = match text_of(field, src).trim() {
                    "output" => Direction::Output,
                    "inout" => Direction::Inout,
                    _ => Direction::Input,
                };
                width = None;
                storage = "";
            }
            "net_port_type" | "variable_port_type" | "data_type_or_implicit" => {
                width = extract_width(field, src);
                storage = match field.kind() {
                    "net_port_type" => first_token(field),
                    "variable_port_type" => first_node(field, "data_type").map_or("", first_token),
                    _ => "",
                };
            }
            "port_identifier" | "simple_identifier" | "escaped_identifier" => {
                let name = text_of(field, src);
                module.ports.push(Port::new(name, direction, width.clone()));
                match storage {
                    "reg" if direction == Direction::Output => {
                        module.port_regs.insert(identifier(name).to_owned());
                    }
                    "supply1" => supply_high(module, name),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

// ── Parameter extraction ────────────────────────────────────────────

fn extract_parameters(declaration: Node, list: Node, src: &[u8], out: &mut Vec<Parameter>) {
    let width = children_of(declaration)
        .filter(|child| matches!(child.kind(), "data_type_or_implicit" | "data_type"))
        .find_map(|child| extract_width(child, src));
    out.extend(
        children_of(list)
            .filter(|child| child.kind() == "param_assignment")
            .filter_map(|assignment| {
                let name = identifiers(assignment, src).next()?;
                let value = children_of(assignment)
                    .find(|child| child.kind() == "constant_param_expression")?;
                Some(Parameter {
                    name: name.into(),
                    default: tokenize_expression(text_of(value, src)),
                    width: width.clone(),
                })
            }),
    );
}

// ── Error detection ────────────────────────────────────────────────

/// Error recovery may swallow a malformed declaration. Only port and
/// parameter errors are fatal here. Procedural bodies stay opaque.
fn interface_issue(node: Node, src: &[u8]) -> Option<&'static str> {
    let errors = walk(node, |parent, child| {
        !parent.is_error() && child.has_error()
    });
    for error in errors.filter(Node::is_error) {
        let text = text_of(error, src).trim_start();
        if text.starts_with("parameter") {
            return Some("malformed parameter");
        }
        if text.starts_with("input") || text.starts_with("output") || text.starts_with("inout") {
            return Some("malformed port declaration");
        }
    }
    None
}

// ── Signal extraction ───────────────────────────────────────────────

/// Only a leading keyword declares storage. A user type can start with
/// the same letters or contain a member with its own storage type.
fn first_token(mut node: Node<'_>) -> &str {
    while let Some(first) = node.child(0) {
        node = first;
    }
    node.kind()
}

pub(super) fn signal_kind_of(node: Node) -> Option<SignalKind> {
    match first_token(node) {
        "wire" => Some(SignalKind::Wire),
        "reg" => Some(SignalKind::Reg),
        _ => None,
    }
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
fn extract_signals(node: Node, src: &[u8], module: &mut VerilogModule) -> Result<(), ParseError> {
    let list_kind = if node.kind() == "net_declaration" {
        "list_of_net_decl_assignments"
    } else {
        "list_of_variable_decl_assignments"
    };
    let mut names = children_of(node)
        .filter(|child| child.kind() == list_kind)
        .flat_map(children_of)
        .filter(|child| {
            matches!(
                child.kind(),
                "net_decl_assignment" | "variable_decl_assignment"
            )
        })
        .filter_map(|assignment| identifiers(assignment, src).next())
        .peekable();
    let Some(kind) = signal_kind_of(node) else {
        if first_token(node) == "supply1" {
            for name in names {
                supply_high(module, name);
            }
        }
        return Ok(());
    };
    if node.has_error() || names.peek().is_none() {
        return Err(malformed_signal(&module.name, node, src));
    }
    let width = extract_width(node, src);
    module
        .signals
        .extend(names.map(|name| Signal::new(name, kind, width.clone())));
    Ok(())
}

/// Visit the target module's declarations in source order. Descend only
/// through declaration wrappers. Nested modules, generate regions,
/// procedural blocks, functions and tasks have separate scopes.
fn collect_declarations<'a>(
    parent: Node<'a>,
    src: &'a [u8],
    module: &mut VerilogModule,
    header_names: &mut Vec<&'a str>,
) -> Result<(), ParseError> {
    for node in children_of(parent) {
        match node.kind() {
            "module_item"
            | "module_ansi_header"
            | "module_nonansi_header"
            | "parameter_port_list"
            | "parameter_port_declaration"
            | "parameter_declaration" => {
                collect_declarations(node, src, module, header_names)?;
            }
            "list_of_param_assignments" => {
                extract_parameters(parent, node, src, &mut module.parameters);
            }
            "list_of_port_declarations" | "port_declaration" => extract_ports(node, src, module),
            // Non-ANSI headers list names whose declarations follow in the body.
            "list_of_ports" => {
                header_names.extend(
                    children_of(node)
                        .filter(|entry| entry.kind() == "port")
                        .flat_map(|entry| identifiers(entry, src)),
                );
            }
            "net_declaration" | "data_declaration" => extract_signals(node, src, module)?,
            "ERROR" if signal_kind_of(node).is_some() => {
                return Err(malformed_signal(&module.name, node, src));
            }
            _ => {}
        }
    }
    Ok(())
}

// ── Module location & preamble trivia ───────────────────────────────

/// Visit modules in document order without searching their bodies.
pub(super) fn modules(root: Node) -> impl Iterator<Item = Node> {
    walk(root, |parent, _| parent.kind() != "module_declaration")
        .filter(|node| node.kind() == "module_declaration")
}

fn module_header(module: Node) -> Option<Node> {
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

fn parse_failure(name: Option<&str>, message: impl Into<String>) -> ParseError {
    ParseError::ParseFailed {
        module: name.unwrap_or("<unknown>").into(),
        message: message.into(),
    }
}

/// Parse a TAPA-generated Verilog module, extracting all interface elements.
pub fn parse_module(source: &str, preferred: Option<&str>) -> Result<VerilogModule, ParseError> {
    const BAD_HEADER: &str = "module header: tree-sitter failed to extract header";
    if source.trim().is_empty() {
        return Err(ParseError::EmptyInput);
    }
    let src = source.as_bytes();
    let tree = sv_parser()
        .parse(src, None)
        .ok_or(ParseError::NoModuleFound)?;
    let root = tree.root_node();
    let mut modules = modules(root).peekable();
    let Some(&first) = modules.peek() else {
        return Err(match broken_header_name(root, src) {
            Some(name) => parse_failure(Some(name), BAD_HEADER),
            None => ParseError::NoModuleFound,
        });
    };
    if children_of(root)
        .take_while(|child| child.end_byte() <= first.start_byte())
        .any(|child| !is_preamble_trivia(child, src))
    {
        return Err(ParseError::NoModuleFound);
    }

    // Even a broken header may leave a module name for diagnostics.
    let module_name = |node| identifiers(module_header(node).unwrap_or(node), src).next();
    let selected = preferred
        .and_then(|top| modules.find(|&node| module_name(node).map(identifier) == Some(top)));
    let module = selected.unwrap_or(first);
    let header = module_header(module);
    let name = module_name(module);
    if let Some(message) = interface_issue(root, src) {
        return Err(parse_failure(name, message));
    }
    let (Some(header), Some(name)) = (header, name) else {
        return Err(parse_failure(name, BAD_HEADER));
    };

    let (body, tail_start) = super::inspection::source_ranges(root, module, header, source)
        .ok_or_else(|| parse_failure(Some(name), "invalid module body boundaries"))?;
    // Keep helper modules, attributes and lifetime qualifiers up to the
    // selected name. An ordinary interface parse writes a fresh header.
    let start = selected
        .and_then(|_| source.substr_range(name))
        .map_or(0, |span| span.start);
    let mut parsed = VerilogModule {
        name: name.into(),
        fifos: Arc::default(),
        leaf_ports: None,
        parameters: Vec::new(),
        ports: Vec::new(),
        signals: Vec::new(),
        port_regs: BTreeSet::new(),
        original: OriginalSource {
            text: source.into(),
            body,
            declaration: start..tail_start,
            zero_driven: super::inspection::zero_driven(module, src),
        }
        .into(),
    };
    let mut header_names = Vec::new();
    collect_declarations(module, src, &mut parsed, &mut header_names)?;
    if !header_names.is_empty() {
        let declared: HashSet<_> = parsed
            .ports
            .iter()
            .map(|port| identifier(&port.name))
            .collect();
        if let Some(missing) = header_names
            .into_iter()
            .find(|p| !declared.contains(identifier(p)))
        {
            return Err(parse_failure(
                Some(name),
                format!("port `{missing}` listed in header but has no declaration"),
            ));
        }
    }

    Ok(parsed)
}
