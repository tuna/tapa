//! Tree-sitter helpers for Verilog parsing.
//!
//! Provides CST-based extraction for module headers, port declarations,
//! and parameter declarations.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write;
use std::sync::{Arc, LazyLock};

use tree_sitter::{Language, Node, Parser};

use crate::emit::ident;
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
fn port_fields<'a>(
    node: Node<'a>,
    src: &'a [u8],
) -> impl Iterator<Item = (Direction, Option<Node<'a>>, Node<'a>)> + 'a {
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
    let mut ty = None;
    fields.filter_map(move |field| {
        match field.kind() {
            "input" | "output" | "inout" | "port_direction" => {
                direction = match text_of(field, src).trim() {
                    "output" => Direction::Output,
                    "inout" => Direction::Inout,
                    _ => Direction::Input,
                };
                ty = None;
            }
            "net_port_type" | "variable_port_type" | "data_type_or_implicit" => ty = Some(field),
            "port_identifier" | "simple_identifier" | "escaped_identifier" => {
                return Some((direction, ty, field))
            }
            _ => {}
        }
        None
    })
}

fn extract_ports(node: Node, src: &[u8], module: &mut VerilogModule) {
    for (direction, ty, field) in port_fields(node, src) {
        let name = text_of(field, src);
        module.ports.push(Port::new(
            name,
            direction,
            ty.and_then(|n| extract_width(n, src)),
        ));
        let storage = ty.and_then(|node| match first_token(node) {
            "var" => first_node(node, "data_type"),
            _ => Some(node),
        });
        match storage.map(first_token) {
            Some("reg") if direction == Direction::Output => {
                module.port_regs.insert(identifier(name).to_owned());
            }
            Some("supply1") => supply_high(module, name),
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
fn visit_declarations<'a>(
    parent: Node<'a>,
    visit: &mut impl FnMut(Node<'a>, Node<'a>) -> Result<(), ParseError>,
) -> Result<(), ParseError> {
    for node in children_of(parent) {
        match node.kind() {
            "module_item"
            | "module_ansi_header"
            | "module_nonansi_header"
            | "parameter_port_list"
            | "parameter_port_declaration"
            | "parameter_declaration" => visit_declarations(node, visit)?,
            _ => visit(parent, node)?,
        }
    }
    Ok(())
}

fn header_ports<'a>(node: Node<'a>, src: &'a [u8]) -> impl Iterator<Item = &'a str> {
    children_of(node)
        .filter(|entry| entry.kind() == "port")
        .flat_map(|entry| identifiers(entry, src))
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

fn parse_tree(src: &[u8]) -> Result<tree_sitter::Tree, ParseError> {
    sv_parser()
        .parse(src, None)
        .ok_or(ParseError::NoModuleFound)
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
    let tree = parse_tree(src)?;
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
    visit_declarations(module, &mut |parent, node| {
        match node.kind() {
            "list_of_param_assignments" => {
                extract_parameters(parent, node, src, &mut parsed.parameters);
            }
            "list_of_port_declarations" | "port_declaration" => {
                extract_ports(node, src, &mut parsed);
            }
            // Non-ANSI headers list names whose declarations follow in the body.
            "list_of_ports" => header_names.extend(header_ports(node, src)),
            "net_declaration" | "data_declaration" => extract_signals(node, src, &mut parsed)?,
            "ERROR" if signal_kind_of(node).is_some() => {
                return Err(malformed_signal(&parsed.name, node, src));
            }
            _ => {}
        }

        Ok(())
    })?;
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

/// Retain unpacked dimensions and initializers after a port name. In
/// either syntax the comma or the end of the node ends the declarator.
fn declarator<'a>(name: Node, src: &'a str) -> &'a str {
    let mut last = name;
    while let Some(next) = last.next_sibling().filter(|n| n.kind() != ",") {
        last = next;
    }
    &src[name.end_byte()..last.end_byte()]
}

impl VerilogModule {
    /// Bridge external names to the existing pins in a copy of the parsed source.
    /// Map each logical identifier consistently across header and body declarations.
    /// Return a fresh name for a renamed input or output and `None` to keep a pin.
    /// Parameters, internal declarations and procedural logic pass through
    /// verbatim, including initializers and unpacked arrays.
    pub fn with_port_aliases(
        &self,
        alias: impl Fn(&str) -> Option<String>,
    ) -> Result<String, ParseError> {
        let source = self.source();
        let src = source.as_bytes();
        let tree = parse_tree(src)?;
        let selected = modules(tree.root_node())
            .find(|m| m.byte_range().contains(&self.original.body.end))
            .ok_or(ParseError::NoModuleFound)?;
        let existing: HashSet<_> = self.signals.iter().map(|s| identifier(&s.name)).collect();
        let mut out = String::with_capacity(source.len());
        let mut assigns = String::new();
        let mut end = 0;
        visit_declarations(selected, &mut |parent, item| {
            let ansi = match item.kind() {
                "list_of_ports" => {
                    for name in header_ports(item, src) {
                        if let Some(alias) = alias(identifier(name)) {
                            let span = source.substr_range(name).unwrap();
                            out.push_str(&source[end..span.start]);
                            let _ = write!(out, "{}", ident(&alias));
                            end = span.end;
                        }
                    }
                    return Ok(());
                }
                "list_of_port_declarations" => true,
                "port_declaration" => false,
                _ => return Ok(()),
            };
            let mut wires = String::new();
            let mut split = false;
            for (i, (direction, ty, name)) in port_fields(item, src).enumerate() {
                let logical = text_of(name, src);
                let replacement = alias(identifier(logical));
                let start = match (ansi, i) {
                    (true, _) => name.parent().unwrap().start_byte(),
                    (false, 0) => item.start_byte(),
                    (false, _) => name.start_byte(),
                };
                // Only the first shorthand pin after a renamed one needs
                // its original type restored. Later pins inherit it.
                let restore_type = split && start == name.start_byte();
                split = replacement.is_some();
                if !split && !restore_type {
                    continue;
                }
                if !ansi && i > 0 {
                    // In the body, splitting a declaration also ends the
                    // preceding one. Leave escaped names and comments intact.
                    let comma = std::iter::successors(name.prev_sibling(), Node::prev_sibling)
                        .find(|n| n.kind() == ",")
                        .ok_or_else(|| {
                            parse_failure(Some(&self.name), "missing port list separator")
                        })?;
                    out.push_str(&source[end..comma.start_byte()]);
                    out.push(';');
                    end = comma.end_byte();
                }
                out.push_str(&source[end..start]);
                let raw = ty.map_or("", |t| text_of(t, src));
                let Some(alias) = replacement else {
                    let _ = write!(out, "{direction} {raw} ");
                    end = start;
                    continue;
                };
                let suffix = declarator(name, source);
                end = name.end_byte() + suffix.len();
                let pin = ident(logical);
                let port = Port::new(&alias, direction, ty.and_then(|n| extract_width(n, src)));
                let _ = write!(out, "{port}");
                if !existing.contains(identifier(logical)) {
                    let net = match ty.map(first_token) {
                        None => "wire",
                        Some("[" | "signed" | "unsigned") => "wire ",
                        _ => "",
                    };
                    let _ = writeln!(wires, "{net}{raw} {pin}{suffix};");
                }
                self.connect_alias(&mut assigns, direction, logical, &alias)?;
            }
            // Declare the logical pin after its port list, before even a
            // leading wire initializer can read it. Assignments can wait for
            // any separate backing declarations to appear.
            let stop = parent.end_byte();
            out.push_str(&source[end..stop]);
            end = stop;
            if !wires.is_empty() {
                out.push('\n');
                out.push_str(&wires);
            }
            Ok(())
        })?;
        if !assigns.is_empty() {
            out.push_str(&source[end..self.original.body.end]);
            out.push('\n');
            out.push_str(&assigns);
            end = self.original.body.end;
        }
        out.push_str(&source[end..]);
        Ok(out)
    }

    fn connect_alias(
        &self,
        assigns: &mut String,
        direction: Direction,
        logical: &str,
        physical: &str,
    ) -> Result<(), ParseError> {
        let (dst, src) = match direction {
            Direction::Input => (logical, physical),
            Direction::Output => (physical, logical),
            Direction::Inout => {
                return Err(parse_failure(
                    Some(&self.name),
                    format!("cannot alias bidirectional pin `{logical}` with an assignment"),
                ))
            }
        };
        let _ = writeln!(assigns, "assign {} = {};", ident(dst), ident(src));
        Ok(())
    }
}
