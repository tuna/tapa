//! Tree-sitter helpers for Verilog parsing.
//!
//! Provides CST-based extraction for module headers, port declarations,
//! and parameter declarations.

use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{Display, Write};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use tree_sitter::{Language, Node, Parser};

use crate::emit::ident;
use crate::error::ParseError;
use crate::module::{identifier, OriginalSource, SignalSyntax};
use crate::param::Parameter;
use crate::port::{Direction, Port, Width, Widths};
use crate::signal::{Signal, SignalKind};
use crate::VerilogModule;

static LANGUAGE: LazyLock<Language> = LazyLock::new(|| tree_sitter_systemverilog::LANGUAGE.into());

pub(super) fn parse_tree(source: &str) -> Result<tree_sitter::Tree, ParseError> {
    let mut parser = Parser::new();
    parser
        .set_language(&LANGUAGE)
        .expect("systemverilog grammar loads");
    parser.parse(source, None).ok_or(ParseError::NoModuleFound)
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

pub(super) fn text_of<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

/// A node's children, without the cursor tree-sitter's `children` needs.
pub(super) fn children_of(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count()).map(move |i| node.child(i).unwrap())
}

pub(super) const ALL: fn(Node) -> bool = |_| true;

/// Parent and child in preorder, with the root as its own parent.
/// Choose which children to visit, or return None to stop at this node.
pub(super) fn walk<'t>(
    root: Node<'t>,
    children: impl Fn(Node<'t>) -> Option<fn(Node) -> bool>,
) -> impl Iterator<Item = (Node<'t>, Node<'t>)> {
    let mut cursor = root.walk();
    let mut parents = vec![(root, ALL)];
    std::iter::from_fn(move || loop {
        let (parent, visit) = *parents.last()?;
        let node = cursor.node();
        let selected = visit(node);
        let filter = if selected { children(node) } else { None };
        match filter {
            Some(test) if cursor.goto_first_child() => parents.push((node, test)),
            _ => {
                while !cursor.goto_next_sibling() {
                    parents.pop();
                    if !cursor.goto_parent() {
                        break;
                    }
                }
            }
        }
        if selected {
            return Some((parent, node));
        }
    })
}

// Only an integer vector type (bit, logic, reg) has one-bit elements.
// Keep an atom, typedef or aggregate whole, including its packed ranges.
fn opaque_type(node: Node) -> bool {
    node.kind() == "data_type"
        && node
            .child(0)
            .is_none_or(|n| n.kind() != "integer_vector_type")
}

// Only the declared type can supply packed ranges and signedness.
// An initializer, an array index or a $bits argument has its own type.
fn type_fields(node: Node) -> impl Iterator<Item = Node> {
    walk(node, |n| match n.kind() {
        _ if opaque_type(n) => None,
        "data_declaration"
        | "net_declaration"
        | "net_port_type"
        | "variable_port_type"
        | "data_type_or_implicit"
        | "data_type"
        | "implicit_data_type" => Some(ALL),
        _ => None,
    })
    .map(|(_, n)| n)
}

fn dimensions<'a>(node: Node<'a>, src: &str) -> Option<(Node<'a>, Width)> {
    let mut ranges =
        type_fields(node).filter(|&n| n.kind() == "packed_dimension" || opaque_type(n));
    let mut first = ranges.next()?;
    if opaque_type(first) && node.kind().ends_with("_port_type") {
        first = node;
    }
    let end = ranges.last().unwrap_or(first).end_byte();
    let width = Width::packed(text_of(first, src).into(), &src[first.end_byte()..end]);
    Some((first, width))
}

// ── Declaration extraction ─────────────────────────────────────────

/// Only immediate identifier children declare names. References in
/// dimensions and initializers belong to their own expression nodes.
fn identifiers<'a>(node: Node<'a>, src: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    children_of(node)
        .filter(|child| matches!(child.kind(), "simple_identifier" | "escaped_identifier"))
        .map(move |child| text_of(child, src))
}

/// Parameter, net and variable lists bind only the first identifier
/// of each assignment. Dimensions and initializers may reference others.
fn assignments<'a>(list: Node<'a>, src: &'a str) -> impl Iterator<Item = (&'a str, Node<'a>)> {
    children_of(list)
        .filter(|n| n.kind().ends_with("_assignment"))
        .filter_map(|n| Some((identifiers(n, src).next()?, n)))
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
    src: &'a str,
) -> impl Iterator<Item = (Direction, Option<Node<'a>>, Node<'a>, Node<'a>)> + 'a {
    let fields = walk(node, |parent| match parent.kind() {
        "list_of_port_declarations"
        | "port_declaration"
        | "input_declaration"
        | "output_declaration"
        | "inout_declaration"
        | "ansi_port_declaration"
        | "net_port_header"
        | "variable_port_header"
        | "list_of_port_identifiers"
        | "list_of_variable_port_identifiers" => Some(ALL),
        _ => None,
    });
    let mut direction = Direction::Input;
    let mut ty = None;
    fields.filter_map(move |(parent, field)| {
        match field.kind() {
            "input" | "output" | "inout" | "port_direction" => {
                direction =
                    Direction::from_keyword(text_of(field, src).trim()).unwrap_or(Direction::Input);
                ty = None;
            }
            "net_port_type" | "variable_port_type" | "data_type_or_implicit" => ty = Some(field),
            "port_identifier" | "simple_identifier" | "escaped_identifier" => {
                return Some((direction, ty, parent, field))
            }
            _ => {}
        }
        None
    })
}

/// The physical port keeps its unpacked dimensions. Only the logical
/// signal keeps an initializer. Leave trailing comments in place.
fn port_suffix(name: Node) -> (usize, Node) {
    let mut unpacked = name.end_byte();
    let mut last = name;
    for item in std::iter::successors(name.next_sibling(), Node::next_sibling)
        .take_while(|n| n.kind() != ",")
        .filter(|&n| !is_comment(n))
    {
        if item.kind().ends_with("_dimension") {
            unpacked = item.end_byte();
        }
        last = item;
    }
    (unpacked, last)
}

// A non-ANSI port can inherit its sign from a separate storage declaration.
// Record only the declarations needed for this edit.
fn body_storage<'a>(
    selected: Node<'a>,
    src: &'a str,
    keep: impl Fn(&str) -> bool,
) -> HashMap<&'a str, bool> {
    declarations(selected)
        .filter(|(_, n)| matches!(n.kind(), "net_declaration" | "data_declaration"))
        .filter(|&(_, node)| {
            children_of(node).any(|ty| {
                matches!(ty.kind(), "net_type" | "var")
                    || (ty.kind() == "data_type_or_implicit"
                        && matches!(first_token(ty), "logic" | "bit" | "reg"))
            })
        })
        .flat_map(|(_, node)| {
            let signed = type_fields(node).any(|t| t.kind() == "signed");
            signal_fields(node, src).map(move |(name, _)| (identifier(name), signed))
        })
        .filter(|(name, _)| keep(name))
        .fold(HashMap::new(), |mut map, (name, sign)| {
            // Conditional declarations contribute their sign in either order.
            *map.entry(name).or_default() |= sign;
            map
        })
}

impl SignalSyntax {
    fn is_qualified(&self, src: &str) -> bool {
        let prefix = src[self.prefix.clone()].trim_end();
        !self.suffix.is_empty()
            || (!prefix.is_empty()
                && (self.kind.is_none() || SignalKind::from_keyword(prefix) != self.kind))
            || !src[self.after_width.clone()].trim().is_empty()
    }
}

// Keep source surrounding the editable width and the name. The type
// can belong to a whole declaration, with a different suffix per name.
fn signal_syntax(
    src: &str,
    kind: Option<SignalKind>,
    ty: Range<usize>,
    dimension: Option<Node>,
    name: &str,
    last: Node,
) -> SignalSyntax {
    let packed = dimension
        .filter(|d| d.end_byte() <= ty.end)
        .map_or(ty.end..ty.end, |d| d.byte_range());
    let head = src[ty.start..packed.start].trim_end_matches([' ', '\t']);
    let end = last.end_byte();
    let mut suffix = src.substr_range(name).unwrap().end..end;
    // The formatter terminates the declared name. A final escaped
    // reference needs its own trailing whitespace.
    if !suffix.is_empty() {
        if name.starts_with('\\') {
            suffix.start = end - src[suffix.clone()].trim_start().len();
        }
        if last
            .descendant_for_byte_range(end - 1, end)
            .is_some_and(|n| n.kind() == "escaped_identifier")
        {
            suffix.end += usize::from(src.as_bytes().get(end).is_some_and(u8::is_ascii_whitespace));
        }
    }
    SignalSyntax {
        kind,
        prefix: ty.start..ty.start + head.len(),
        after_width: packed.end..ty.end,
        suffix,
    }
}

fn extract_ports(node: Node, src: &str, module: &mut VerilogModule) {
    for (direction, ty, _, field) in port_fields(node, src) {
        let name = text_of(field, src);
        let (dimension, width) = ty.and_then(|t| dimensions(t, src)).unzip();
        let port = Port::new(name, direction, width);
        let kind = match ty.map(first_token) {
            Some("supply1") => {
                supply_high(module, name);
                None
            }
            _ if port.has_opaque_type() => None,
            Some("reg" | "var" | "logic" | "bit") if direction == Direction::Output => {
                Some(SignalKind::Reg)
            }
            Some("wire" | "logic") => Some(SignalKind::Wire),
            _ => None,
        };
        module.ports.push(port);
        let (_, last) = port_suffix(field);
        let start = field.start_byte();
        let ty = ty.map_or(start..start, |t| t.byte_range());
        let raw = signal_syntax(src, kind, ty, dimension, name, last);
        if kind == Some(SignalKind::Reg) || raw.is_qualified(src) {
            module.port_syntax.insert(identifier(name).into(), raw);
        }
    }
}

// ── Parameter extraction ────────────────────────────────────────────

fn extract_parameters(declaration: Node, list: Node, src: &str, out: &mut Vec<Parameter>) {
    let data_type = children_of(declaration)
        .find(|child| matches!(child.kind(), "data_type_or_implicit" | "data_type"))
        .map_or("", |ty| text_of(ty, src));
    for (name, assignment) in assignments(list, src) {
        if let Some(value) =
            children_of(assignment).find(|n| n.kind() == "constant_param_expression")
        {
            out.push(Parameter {
                name: name.into(),
                default: text_of(value, src).into(),
                data_type: data_type.into(),
            });
        }
    }
}

// ── Error detection ────────────────────────────────────────────────

/// Error recovery may swallow a malformed declaration. Only port and
/// parameter errors are fatal here. Procedural bodies stay opaque.
fn interface_issue(node: Node, src: &str) -> Option<&'static str> {
    let errors = walk(node, |node| {
        (!node.is_error()).then_some(|child| child.has_error())
    });
    for (_, error) in errors.filter(|(_, node)| node.is_error()) {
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
    SignalKind::from_keyword(first_token(node))
}

/// `ParseFailed` for a malformed wire/reg declaration node.
fn malformed_signal(module: &str, node: Node, src: &str) -> ParseError {
    let line = text_of(node, src).trim_start().lines().next().unwrap_or("");
    ParseError::ParseFailed {
        module: module.to_owned(),
        message: format!("malformed signal declaration: {line}"),
    }
}

fn signal_fields<'a>(node: Node<'a>, src: &'a str) -> impl Iterator<Item = (&'a str, Node<'a>)> {
    children_of(node)
        .filter(|n| n.kind().ends_with("_decl_assignments"))
        .flat_map(|list| assignments(list, src))
}

/// Extract editable wire/reg declarations. Other declarations stay
/// in the body and can supply storage to a non-ANSI port.
fn extract_signals(
    node: Node,
    start: usize,
    src: &str,
    module: &mut VerilogModule,
) -> Result<(), ParseError> {
    let mut names = signal_fields(node, src).peekable();
    let Some(kind) = signal_kind_of(node) else {
        if first_token(node) == "supply1" {
            for (name, _) in signal_fields(node, src) {
                supply_high(module, name);
            }
        }
        return Ok(());
    };
    let Some((_, first)) = names.peek().filter(|_| !node.has_error()) else {
        return Err(malformed_signal(&module.name, node, src));
    };
    let (dimension, width) = dimensions(node, src).unzip();
    // A shared type precedes the first name in a comma-separated list.
    let ty = start..first.start_byte();
    for (name, assignment) in names {
        module.signals.push(Signal::new(name, kind, width.clone()));
        if assignment.end_byte() <= module.original.body.start {
            let raw = signal_syntax(src, Some(kind), ty.clone(), dimension, name, assignment);
            if raw.is_qualified(src) {
                module.signal_syntax.insert(identifier(name).into(), raw);
            }
        }
    }
    Ok(())
}

/// Visit the target module's declarations in source order. Descend only
/// through declaration wrappers. Nested modules, generate regions,
/// procedural blocks, functions and tasks have separate scopes.
fn declarations(module: Node) -> impl Iterator<Item = (Node, Node)> {
    walk(module, move |node| match node.kind() {
        "module_item"
        | "module_ansi_header"
        | "module_nonansi_header"
        | "parameter_port_list"
        | "parameter_port_declaration"
        | "parameter_declaration" => Some(ALL),
        _ if node == module => Some(ALL),
        _ => None,
    })
}

fn header_ports<'a>(node: Node<'a>, src: &'a str) -> impl Iterator<Item = &'a str> {
    children_of(node)
        .filter(|entry| entry.kind() == "port")
        .flat_map(|entry| identifiers(entry, src))
}

// ── Module location & preamble trivia ───────────────────────────────

/// Visit modules in document order without searching their bodies.
pub(super) fn modules(root: Node) -> impl Iterator<Item = Node> {
    walk(root, |node| {
        (node.kind() != "module_declaration").then_some(ALL)
    })
    .filter_map(|(_, node)| (node.kind() == "module_declaration").then_some(node))
}

fn module_header(module: Node) -> Option<Node> {
    module.child_by_field_name("header").or_else(|| {
        children_of(module)
            .find(|node| matches!(node.kind(), "module_nonansi_header" | "module_ansi_header"))
    })
}

pub(super) fn is_comment(node: Node) -> bool {
    matches!(node.kind(), "one_line_comment" | "block_comment")
}

pub(super) fn is_trivia(node: Node) -> bool {
    is_comment(node) || node.kind() == "attribute_instance"
}

/// Whether a node sitting before the module is trivia the module scan
/// may skip: comments, attributes, and compiler directives. Any other
/// leading token rejects the parse.
fn is_preamble_trivia(node: Node, src: &str) -> bool {
    let text = text_of(node, src).trim_start();
    is_trivia(node) || text.starts_with('`') || (node.kind() == "ERROR" && text.starts_with("(*"))
}

/// Name from a header too broken for tree-sitter to recover a
/// `module_declaration`: the first non-trivia node must begin with the
/// `module` keyword.
fn broken_header_name<'a>(root: Node<'a>, src: &'a str) -> Option<&'a str> {
    let first = children_of(root).find(|node| !is_preamble_trivia(*node, src))?;
    let rest = text_of(first, src).trim_start().strip_prefix("module")?;
    if rest.starts_with(|c: char| c.is_ascii_alphanumeric()) {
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

#[derive(Clone, Copy)]
pub enum Selection<'a> {
    First,
    Prefer(&'a str),
    Task(&'a str),
}

/// Parse a TAPA-generated Verilog module, extracting all interface elements.
pub fn parse_module(src: &str, selection: Selection<'_>) -> Result<VerilogModule, ParseError> {
    const BAD_HEADER: &str = "module header: tree-sitter failed to extract header";
    if src.trim().is_empty() {
        return Err(ParseError::EmptyInput);
    }
    let tree = parse_tree(src)?;
    let root = tree.root_node();
    let mut modules = modules(root).peekable();
    let Some(&first) = modules.peek() else {
        let name = broken_header_name(root, src).ok_or(ParseError::NoModuleFound)?;
        return Err(parse_failure(Some(name), BAD_HEADER));
    };
    let mut guarded = false;
    for node in children_of(root).take_while(|node| node.end_byte() <= first.start_byte()) {
        if !is_preamble_trivia(node, src) {
            return Err(ParseError::NoModuleFound);
        }
        guarded |= node.kind() == "conditional_compilation_directive";
    }

    let source: Arc<str> = src.into();
    let src = source.as_ref();
    // Even a broken header may leave a module name for diagnostics.
    let module_name = |node| identifiers(module_header(node).unwrap_or(node), src).next();
    let selected = match selection {
        Selection::First => None,
        Selection::Prefer(top) | Selection::Task(top) => {
            modules.find(|&node| module_name(node).map(identifier) == Some(top))
        }
    };
    let module = selected.unwrap_or(first);
    if let Some(message) = interface_issue(root, src) {
        return Err(parse_failure(module_name(module), message));
    }
    let read = |module, keep| {
        let name = module_name(module);
        let (Some(header), Some(name)) = (module_header(module), name) else {
            return Err(parse_failure(name, BAD_HEADER));
        };
        if let Selection::Task(expected) = selection {
            if identifier(name) != expected {
                return Err(parse_failure(Some(name), format!("expected `{expected}`")));
            }
            if children_of(header)
                .take_while(|node| text_of(*node, src) != name)
                .any(|node| node.is_error())
            {
                return Err(parse_failure(
                    Some(name),
                    "expected a literal task module name",
                ));
            }
        }
        extract_module(root, module, header, name, &source, keep)
    };
    let keep_prefix = selected.is_some()
        && (module != first || guarded || matches!(selection, Selection::Prefer(_)));
    let mut parsed = read(module, keep_prefix)?;
    if let Selection::Task(top) = selection {
        let mut previous = module.end_byte();
        let mut guards =
            children_of(root).filter(|n| n.kind() == "conditional_compilation_directive");
        for next in modules.filter(|&node| module_name(node).map(identifier) == Some(top)) {
            if !keep_prefix
                || !guards.any(|n| n.start_byte() >= previous && n.end_byte() <= next.start_byte())
            {
                return Err(parse_failure(
                    Some(top),
                    "duplicate task module declaration",
                ));
            }
            let variant = read(next, true)?;
            if !parsed.same_ports(&variant) {
                return Err(parse_failure(
                    Some(top),
                    "conflicting conditional task interfaces",
                ));
            }
            let raw = Arc::get_mut(&mut parsed.original).expect("freshly parsed module");
            raw.zero_driven
                .retain(|pin| variant.original.zero_driven.contains(pin));
            raw.alternatives.push(variant);
            previous = next.end_byte();
        }
    }
    Ok(parsed)
}

fn new_module(name: &str, ports: Vec<Port>, original: OriginalSource) -> VerilogModule {
    VerilogModule {
        name: name.into(),
        fifos: Arc::default(),
        leaf_ports: None,
        parameters: Vec::new(),
        ports,
        signals: Vec::new(),
        port_syntax: BTreeMap::new(),
        signal_syntax: BTreeMap::new(),
        original: original.into(),
    }
}

fn extract_declarations(
    module: Node,
    src: &str,
    parsed: &mut VerilogModule,
) -> Result<(), ParseError> {
    // Attribute nodes precede their declarations. Carry their start across
    // comments so each declaration needs no backward scan over siblings.
    let mut attributes = None;
    for (parent, node) in declarations(module).filter(|&(_, node)| !is_comment(node)) {
        let start = attributes.take().unwrap_or_else(|| node.start_byte());
        match node.kind() {
            "attribute_instance" => attributes = Some(start),
            "list_of_param_assignments" => {
                extract_parameters(parent, node, src, &mut parsed.parameters);
            }
            "list_of_port_declarations" | "port_declaration" => {
                extract_ports(node, src, parsed);
            }
            "net_declaration" | "data_declaration" => {
                extract_signals(node, start, src, parsed)?;
            }
            "ERROR" if signal_kind_of(node).is_some() => {
                return Err(malformed_signal(&parsed.name, node, src));
            }
            _ => {}
        }
    }
    Ok(())
}

fn extract_module(
    root: Node,
    module: Node,
    header: Node,
    name: &str,
    source: &Arc<str>,
    keep_prefix: bool,
) -> Result<VerilogModule, ParseError> {
    let src = source.as_ref();
    let (body, tail_start) = super::inspection::source_ranges(root, module, header, src)
        .ok_or_else(|| parse_failure(Some(name), "invalid module body boundaries"))?;
    let start = src
        .substr_range(name)
        .filter(|_| keep_prefix)
        .map_or(0, |span| span.start);
    let mut parsed = new_module(
        name,
        Vec::new(),
        OriginalSource {
            text: source.clone(),
            alternatives: Vec::new(),
            body,
            declaration: start..tail_start,
            zero_driven: super::inspection::zero_driven(module, src),
        },
    );
    let non_ansi = children_of(header).find(|n| n.kind() == "list_of_ports");
    extract_declarations(module, src, &mut parsed)?;
    // For positional connections the header fixes the order, even when
    // the body groups declarations by direction or type.
    if let Some(list) = non_ansi {
        let ports = parsed.port_names();
        if !header_ports(list, src).map(identifier).eq(ports.clone()) {
            let declared = ports.collect::<HashSet<_>>();
            let mut order = BTreeMap::new();
            for (index, pin) in header_ports(list, src).enumerate() {
                let id = identifier(pin);
                if !declared.contains(id) {
                    return Err(parse_failure(
                        Some(name),
                        format!("port `{pin}` listed in header but has no declaration"),
                    ));
                }
                order.entry(id).or_insert(index);
            }
            parsed
                .ports
                .sort_by_cached_key(|p| order.get(identifier(&p.name)).unwrap_or(&usize::MAX));
        }
    }
    Ok(parsed)
}

impl VerilogModule {
    /// A body net may back a port, but not a second net.
    pub(crate) fn port_storage(
        &self,
        body: &str,
    ) -> Result<HashMap<&str, Option<SignalKind>>, crate::BuilderError> {
        use crate::BuilderError;
        let mut backing = HashMap::new();
        if !self.signals.is_empty() {
            backing.extend(self.port_names().map(|p| (p, None)));
            for signal in &self.signals {
                if let Some(slot) = backing.get_mut(identifier(&signal.name)) {
                    *slot = Some(signal.kind);
                }
            }
            backing.retain(|_, k| k.is_some());
        }
        let error = super::inspection::with_body(body, |node, src| {
            let mut parsed = new_module("", Vec::new(), OriginalSource::default());
            extract_declarations(node, src, &mut parsed).ok()?;
            let declared = LazyCell::new(|| self.declared_names().collect::<BTreeSet<_>>());
            if let Some(name) = parsed.declared_names().find(|name| declared.contains(name)) {
                return Some(BuilderError::DeclaredInBody {
                    module: self.name.clone(),
                    name: name.into(),
                });
            }
            let storage = body_storage(node, src, |id| declared.contains(id));
            if storage.is_empty() {
                return None;
            }
            for signal in &self.signals {
                let name = identifier(&signal.name);
                if storage.contains_key(name) {
                    return Some(BuilderError::DuplicateSignal(name.into()));
                }
            }
            for name in self.port_names().filter(|p| storage.contains_key(p)) {
                backing.insert(name, None);
            }
            None
        });
        error.map_or(Ok(backing), Err)
    }

    /// Start a generated interface with uniquely named ports. Contextual
    /// keywords and escaped identifiers require checking in their declaration.
    pub(crate) fn generated(name: &str, ports: Vec<Port>) -> Result<Self, ParseError> {
        let invalid = |message| parse_failure(Some(name), message);
        let simple = |id: &str| tapa_ir::port::is_ascii_identifier(id) && !is_literal_token(id);
        let mut seen = HashSet::with_capacity(ports.len());
        let mut ordinary = simple(name);
        for pin in &ports {
            ordinary &= simple(&pin.name);
            if !seen.insert(identifier(&pin.name)) {
                return Err(invalid(format!("duplicate generated port `{}`", pin.name)));
            }
        }
        if identifier(name).is_empty() || seen.contains("") {
            return Err(invalid(crate::BuilderError::EmptyName.to_string()));
        }
        if !ordinary {
            let pins = crate::port_declarations(&ports);
            let parsed = Self::parse(&format!("module {name} (\n{pins});\nendmodule"))?;
            if parsed.name != name || parsed.ports != ports {
                return Err(invalid(
                    "generated interface changed during parsing, check Verilog identifiers".into(),
                ));
            }
        }
        Ok(new_module(name, ports, OriginalSource::default()))
    }

    fn same_ports(&self, other: &Self) -> bool {
        let left = Widths::new(&self.parameters);
        let right = Widths::new(&other.parameters);
        let same_params = self.parameters == other.parameters;
        self.ports.len() == other.ports.len()
            && self.ports.iter().zip(&other.ports).all(|(a, b)| {
                identifier(&a.name) == identifier(&b.name)
                    && a.direction == b.direction
                    && ((same_params && a.width == b.width)
                        || left.bits(a).zip(right.bits(b)).is_some_and(|(x, y)| x == y))
            })
    }

    fn signed_port(&self, id: &str) -> bool {
        self.port_syntax.get(id).is_some_and(|ty| {
            ty.kind.is_none() && self.source()[ty.prefix.clone()].starts_with("signed")
        })
    }

    // XSim propagates an inherited sign through a comma group. Icarus
    // applies it only to the port. An explicit signed type works for both.
    fn inherited_sign(
        &self,
        node: Node,
        renamed_signed: &HashSet<&str>,
    ) -> Result<Option<usize>, ParseError> {
        let names = || signal_fields(node, self.source()).map(|(name, _)| identifier(name));
        let Some(pin) = names().find(|name| renamed_signed.contains(name)) else {
            return Ok(None);
        };
        let mut shared = names().all(|name| self.signed_port(name));
        let mut insert = None;
        for item in type_fields(node) {
            match item.kind() {
                "signed" => return Ok(None),
                "unsigned" => shared = false,
                "integer_vector_type" => {
                    shared &= node.kind() == "data_declaration";
                    insert = Some(item.end_byte());
                }
                "var" | "net_type" | "drive_strength" | "vectored" | "scalared" => {
                    insert = Some(item.end_byte());
                }
                _ if opaque_type(item) => return Ok(None),
                _ => {}
            }
        }
        if !shared && insert.is_some() {
            let message = format!(
                "cannot safely alias signed port `{pin}`. Give it its own signed storage declaration"
            );
            return Err(parse_failure(Some(&self.name), message));
        }
        Ok(insert)
    }

    fn bridge(
        &self,
        out: &mut String,
        direction: Direction,
        logical: &str,
        external: &str,
        copied_type: Option<Node>,
    ) -> Result<(), ParseError> {
        let (lhs, rhs) = match direction {
            Direction::Input => (logical, external),
            Direction::Output => (external, logical),
            Direction::Inout => {
                let message =
                    format!("cannot alias bidirectional pin `{logical}` with an assignment");
                return Err(parse_failure(Some(&self.name), message));
            }
        };
        // A second declaration of the same inline enum redefines its literals.
        if copied_type.is_some_and(|ty| children_of(ty).any(|t| first_token(t) == "enum")) {
            let message = format!(
                "cannot alias inline enum pin `{logical}`. Declare its type with a named typedef"
            );
            return Err(parse_failure(Some(&self.name), message));
        }
        let _ = writeln!(out, "assign {} = {};", ident(lhs), ident(rhs));
        Ok(())
    }

    /// Bridge external names to the existing pins in a copy of the parsed source.
    /// A generated header has no source and returns [`ParseError::NoModuleFound`].
    /// Map each logical identifier consistently across header and body declarations.
    /// Return a fresh name for a renamed input or output and `None` to keep a pin.
    /// A separate backing declaration keeps the sign inherited from its
    /// ports when they agree on the shared type. An ambiguous sign
    /// on a renamed pin is an error, including when storage branches
    /// disagree on its inherited sign. Use a named typedef for an enum
    /// that needs both a physical and a local declaration.
    /// Parameters, internal declarations and procedural logic pass through
    /// verbatim, including initializers and unpacked arrays.
    pub fn with_port_aliases(
        &self,
        alias: impl Fn(&str) -> Option<String>,
    ) -> Result<String, ParseError> {
        let src = self.source();
        let tree = parse_tree(src)?;
        let mut out = String::with_capacity(src.len());
        let mut end = 0;
        let mut nodes = modules(tree.root_node());
        for module in self.variants() {
            let selected = nodes
                .find(|m| m.byte_range().contains(&module.original.body.end))
                .ok_or(ParseError::NoModuleFound)?;
            module.write_port_aliases(selected, &alias, |span, value| {
                out.push_str(&src[end..span.start]);
                let _ = write!(out, "{value}");
                end = span.end;
            })?;
        }
        out.push_str(&src[end..]);
        Ok(out)
    }

    fn write_port_aliases(
        &self,
        selected: Node,
        alias: &impl Fn(&str) -> Option<String>,
        mut replace: impl FnMut(Range<usize>, &dyn Display),
    ) -> Result<(), ParseError> {
        let src = self.source();
        let storage = LazyCell::new(|| {
            let names = LazyCell::new(|| self.port_names().collect::<HashSet<_>>());
            body_storage(selected, src, |id| names.contains(id))
        });
        let mut renamed_signed = HashSet::new();
        let mut assigns = String::new();
        for (parent, item) in declarations(selected) {
            let ansi = match item.kind() {
                "list_of_ports" => {
                    for name in header_ports(item, src) {
                        let id = identifier(name);
                        if let Some(alias) = alias(id) {
                            replace(src.substr_range(name).unwrap().into(), &ident(&alias));
                            if storage.get(id).is_some_and(|&s| s || self.signed_port(id)) {
                                renamed_signed.insert(id);
                            }
                        }
                    }
                    continue;
                }
                "net_declaration" | "data_declaration" if !renamed_signed.is_empty() => {
                    if let Some(at) = self.inherited_sign(item, &renamed_signed)? {
                        replace(at..at, &" signed");
                    }
                    continue;
                }
                "list_of_port_declarations" => true,
                "port_declaration" => false,
                _ => continue,
            };
            let mut wires = String::new();
            let mut split = false;
            for (i, (direction, ty, declaration, name)) in port_fields(item, src).enumerate() {
                let logical = text_of(name, src);
                let id = identifier(logical);
                let replacement = alias(id);
                let start = match (ansi, i) {
                    (true, _) => declaration.start_byte(),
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
                    replace(comma.byte_range(), &';');
                }
                let raw = ty.map_or("", |t| text_of(t, src));
                let Some(alias) = replacement else {
                    replace(start..start, &format_args!("{direction} {raw} "));
                    continue;
                };
                let (dimensions, last) = port_suffix(name);
                let end = last.end_byte();
                let unpacked = &src[name.end_byte()..dimensions];
                let storage_sign = storage.get(id).copied();
                let kind = ty.map(first_token);
                let net = match kind {
                    None => "wire",
                    Some("[" | "signed" | "unsigned") => "wire ",
                    _ => "",
                };
                let storage = format_args!("{net}{raw}");
                let range = raw.strip_prefix("unsigned").unwrap_or(raw).trim_start();
                let physical = match kind {
                    Some("reg") => format_args!("wire{}", raw.strip_prefix("reg").unwrap_or(raw)),
                    None | Some("[" | "unsigned") if !ansi && storage_sign == Some(true) => {
                        format_args!("wire signed {range}")
                    }
                    _ => storage,
                };
                let pin = ident(&alias);
                let external = format_args!("{direction} {physical} {pin}{unpacked}");
                replace(start..end, &external);
                if storage_sign.is_none() {
                    let suffix = &src[name.end_byte()..end];
                    let _ = writeln!(wires, "{storage} {}{suffix};", ident(logical));
                }
                let copied = ty.filter(|_| storage_sign.is_none());
                self.bridge(&mut assigns, direction, logical, &alias, copied)?;
            }
            // Declare the logical pin after its port list, before even a
            // leading wire initializer can read it. Assignments can wait for
            // any separate backing declarations to appear.
            if !wires.is_empty() {
                let at = parent.end_byte();
                replace(at..at, &format_args!("\n{wires}"));
            }
        }
        if !assigns.is_empty() {
            let at = self.original.body.end;
            replace(at..at, &format_args!("\n{assigns}"));
        }
        Ok(())
    }
}
