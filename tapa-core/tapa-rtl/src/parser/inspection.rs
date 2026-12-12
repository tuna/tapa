//! Conservative inspection of original RTL through a transient CST.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::LazyLock;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Query, QueryCursor};

use super::tree_sitter::{
    children_of, find_first_module, signal_kind_of, sv_language, sv_parser, text_of,
};

pub fn is_hls_signal(name: &str) -> bool {
    use tapa_protocol::{HLS_CE_REG, HLS_FSM_CS, HLS_FSM_NS, HLS_RST_INV};
    matches!(name, HLS_CE_REG | HLS_RST_INV)
        || [HLS_FSM_CS, HLS_FSM_NS, "ap_ST_fsm"].iter().any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|s| s.is_empty() || s.starts_with('_'))
        })
        || name.ends_with("_blk_n")
        || name
            .rsplit_once("_blk_n_")
            .is_some_and(|(_, ch)| tapa_protocol::m_axi_channel(ch).is_some())
}

fn hls_artifact(node: Node, src: &[u8]) -> bool {
    use tapa_protocol::{HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY};
    let first = || node.named_child(0).map_or("", |n| text_of(n, src));
    let owned = match node.kind() {
        "simple_identifier" => return is_hls_signal(text_of(node, src)),
        "attribute_instance"
        | "generate_region"
        | "conditional_generate_construct"
        | "loop_generate_construct" => return false,
        "named_port_connection" => {
            return children_of(node).any(|n| n.kind() == "expression" && hls_artifact(n, src))
        }
        "initial_construct" => first().split([':', ' ', '\n', '\r', '\t']).next() == Some("begin"),
        "net_assignment" => matches!(first(), HANDSHAKE_DONE | HANDSHAKE_IDLE | HANDSHAKE_READY),
        "module_instantiation" | "interface_instantiation" | "name_of_instance" => {
            first().ends_with("_regslice_both")
        }
        _ => false,
    };
    owned || children_of(node).any(|child| hls_artifact(child, src))
}

/// Drop whole module items so multiline instances, nested blocks and
/// neighboring statements on the same line keep their syntax intact.
pub fn clean_hls_body(body: &str) -> Option<String> {
    const HEADER: &str = "module Body();\n";
    if body.is_empty() {
        return None;
    }
    let source = format!("{HEADER}{body}\nendmodule");
    let src = source.as_bytes();
    let tree = sv_parser().parse(src, None)?;
    let module = find_first_module(tree.root_node())?;
    let mut result = String::new();
    let mut start = HEADER.len();
    let end = start + body.len();
    for item in children_of(module).filter(|n| n.kind() == "module_item") {
        if item.end_byte() > end || !hls_artifact(item, src) {
            continue;
        }
        result.push_str(&source[start..item.start_byte()]);
        // A single assign or declaration can own several independent names.
        if let Some(list) = children_of(item).flat_map(children_of).find(|n| {
            matches!(
                n.kind(),
                "list_of_net_assignments"
                    | "list_of_net_decl_assignments"
                    | "list_of_variable_decl_assignments"
                    | "list_of_param_assignments"
            )
        }) {
            let kept = children_of(list)
                .filter(|n| n.kind().ends_with("_assignment") && !hls_artifact(*n, src))
                .map(|n| text_of(n, src))
                .collect::<Vec<_>>();
            if !kept.is_empty() {
                result.push_str(&source[item.start_byte()..list.start_byte()]);
                result.push_str(&kept.join(", "));
                result.push_str(&source[list.end_byte()..item.end_byte()]);
            }
        }
        start = item.end_byte();
    }
    result.push_str(&source[start..end]);
    Some(result)
}

static Q_DRIVER_USES: LazyLock<Query> = LazyLock::new(|| {
    Query::new(
        &sv_language(),
        "[(net_lvalue) (variable_lvalue) (nonrange_variable_lvalue)] @lhs
         [(module_instantiation) (interface_instantiation) (program_instantiation)
          (checker_instantiation) (gate_instantiation) (udp_instantiation)
          (subroutine_call) (function_subroutine_call)
          (net_decl_assignment) (variable_decl_assignment)] @ambiguous",
    )
    .expect("Q_DRIVER_USES parses")
});

/// Plain zero literals, with optional parentheses; no constant folding.
fn is_zero_expression(node: Node, src: &[u8]) -> bool {
    match node.kind() {
        "unbased_unsized_literal" => text_of(node, src) == "'0",
        "unsigned_number" => text_of(node, src).chars().all(|ch| ch == '0' || ch == '_'),
        "decimal_number" | "binary_number" | "octal_number" | "hex_number" => {
            node.child_by_field_name("value").map_or_else(
                || {
                    node.named_child(0)
                        .is_some_and(|child| is_zero_expression(child, src))
                },
                |value| text_of(value, src).chars().all(|ch| ch == '0' || ch == '_'),
            )
        }
        "expression"
        | "primary"
        | "primary_literal"
        | "integral_number"
        | "mintypmax_expression" => {
            let mut cursor = node.walk();
            let mut children = node
                .named_children(&mut cursor)
                .filter(|child| !matches!(child.kind(), "one_line_comment" | "block_comment"));
            let Some(child) = children.next() else {
                return false;
            };
            children.next().is_none() && is_zero_expression(child, src)
        }
        _ => false,
    }
}

/// Only assignments directly in the module, without delay or drive strength,
/// establish a constant driver. Generate and procedural scopes stay unknown.
fn is_module_zero_assignment(lhs: Node, module: Node, src: &[u8]) -> bool {
    let Some(assignment) = lhs.parent().filter(|node| node.kind() == "net_assignment") else {
        return false;
    };
    let Some(rhs) = assignment.named_child(1) else {
        return false;
    };
    if !is_zero_expression(rhs, src) {
        return false;
    }
    let mut node = assignment;
    while let Some(parent) = node.parent() {
        if parent.id() == module.id() {
            return true;
        }
        if !matches!(
            parent.kind(),
            "list_of_net_assignments" | "continuous_assign" | "module_item"
        ) || (parent.kind() == "continuous_assign" && parent.named_child_count() != 1)
        {
            return false;
        }
        node = parent;
    }
    false
}

fn record_identifiers<'a>(
    node: Node<'a>,
    src: &'a [u8],
    proven_name: Option<&str>,
    names: &mut BTreeMap<&'a str, bool>,
) {
    if node.kind() == "simple_identifier" {
        let name = text_of(node, src);
        let proven = proven_name == Some(name);
        names
            .entry(name)
            .and_modify(|previous| *previous &= proven)
            .or_insert(proven);
    } else {
        for child in children_of(node) {
            record_identifiers(child, src, proven_name, names);
        }
    }
}

/// Collect names with only plain module-scope zero assignments. Other lvalues,
/// initializers, instance connections and subroutine arguments stay ambiguous.
pub fn unconditionally_zero_driven_names(source: &str) -> BTreeSet<String> {
    let src = source.as_bytes();
    let mut parser = sv_parser();
    let Some(tree) = parser.parse(src, None) else {
        return BTreeSet::new();
    };
    let Some(module) = find_first_module(tree.root_node()) else {
        return BTreeSet::new();
    };
    if module.has_error() {
        return BTreeSet::new();
    }

    let mut names = BTreeMap::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&Q_DRIVER_USES, module, src);
    while let Some(found) = matches.next() {
        let capture = found.captures()[0];
        let lhs = capture.node;
        if matches!(
            lhs.kind(),
            "net_decl_assignment" | "variable_decl_assignment"
        ) && !children_of(lhs).any(|child| child.kind() == "=")
        {
            continue;
        }
        let proven_name = (capture.index == 0 && is_module_zero_assignment(lhs, module, src))
            .then(|| text_of(lhs, src));
        record_identifiers(lhs, src, proven_name, &mut names);
    }
    names
        .into_iter()
        .filter_map(|(name, proven)| proven.then_some(name))
        .map(str::to_owned)
        .collect()
}

/// Declarations reconstructed by the mutable interface, plus their attributes
/// and surrounding comments. Everything after this contiguous prefix remains
/// original source text, including nested declarations and instance closures.
/// A `localparam` is not reconstructed, so the prefix ends at one.
fn is_declaration_prefix(node: Node, src: &[u8]) -> bool {
    match node.kind() {
        "port_declaration"
        | "parameter_declaration"
        | "attribute_instance"
        | "one_line_comment"
        | "block_comment" => true,
        "net_declaration" | "data_declaration" => signal_kind_of(node, src).is_some(),
        "module_item" => node
            .named_children(&mut node.walk())
            .all(|child| is_declaration_prefix(child, src)),
        _ => false,
    }
}

/// Preserve the original body after the leading declarations, and the
/// source after the first module. Validate every byte boundary before
/// dropping the syntax tree.
pub(super) fn source_ranges(
    root: Node,
    module: Node,
    header: Node,
    source: &str,
) -> Option<(Range<usize>, usize)> {
    let src = source.as_bytes();
    let body_end = children_of(module)
        .find(|node| node.kind() == "endmodule")
        .map_or_else(|| module.end_byte(), |node| node.start_byte());
    let mut body_start = header.end_byte();
    for child in children_of(module) {
        if child.end_byte() <= header.end_byte() {
            continue;
        }
        if child.kind() == "endmodule" || !is_declaration_prefix(child, src) {
            break;
        }
        if !matches!(
            child.kind(),
            "attribute_instance" | "one_line_comment" | "block_comment"
        ) {
            body_start = child.end_byte();
        }
    }
    // The comment on the terminator's own line is replaced by the emitted
    // `endmodule //name`; every later node starts the preserved tail.
    let tail_start = children_of(root)
        .filter(|node| node.start_byte() >= module.end_byte())
        .find(|node| {
            !(node.start_position().row == module.end_position().row
                && matches!(node.kind(), "one_line_comment" | "block_comment"))
        })
        .map_or_else(|| source.len(), |node| node.start_byte());
    let body = body_start..body_end;
    source.get(body.clone())?;
    source.get(tail_start..)?;
    Some((body, tail_start))
}
