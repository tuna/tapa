//! Conservative inspection of original RTL through a transient CST.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use tree_sitter::Node;

use super::tree_sitter::{
    children_of, find_first_module, signal_kind_of, sv_parser, text_of, walk,
};
use crate::module::identifier;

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
    walk(node, |parent, child| match parent.kind() {
        "attribute_instance"
        | "generate_region"
        | "conditional_generate_construct"
        | "loop_generate_construct" => false,
        "named_port_connection" => child.kind() == "expression",
        _ => true,
    })
    .any(|node| {
        let first = || node.named_child(0).map_or("", |n| text_of(n, src));
        match node.kind() {
            "simple_identifier" => is_hls_signal(text_of(node, src)),
            "initial_construct" => {
                first().split([':', ' ', '\n', '\r', '\t']).next() == Some("begin")
            }
            "net_assignment" => {
                matches!(first(), HANDSHAKE_DONE | HANDSHAKE_IDLE | HANDSHAKE_READY)
            }
            "module_instantiation" | "interface_instantiation" | "name_of_instance" => {
                first().ends_with("_regslice_both")
            }
            _ => false,
        }
    })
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

/// Plain zero literals, with optional parentheses. Each wrapper must
/// enclose exactly one expression, so an operator can never prove zero.
fn is_zero_expression(mut node: Node, src: &[u8]) -> bool {
    loop {
        match node.kind() {
            "unbased_unsized_literal" => return text_of(node, src) == "'0",
            "unsigned_number" | "decimal_number" | "binary_number" | "octal_number"
            | "hex_number" => {
                let digits = node.child_by_field_name("value").unwrap_or(node);
                return text_of(digits, src)
                    .chars()
                    .all(|ch| ch == '0' || ch == '_');
            }
            "expression"
            | "primary"
            | "primary_literal"
            | "integral_number"
            | "mintypmax_expression" => {}
            _ => return false,
        }
        let mut children = children_of(node).filter(|child| {
            child.is_named() && !matches!(child.kind(), "one_line_comment" | "block_comment")
        });
        let (Some(child), None) = (children.next(), children.next()) else {
            return false;
        };
        node = child;
    }
}

fn driver_use(node: Node) -> bool {
    match node.kind() {
        "net_decl_assignment" | "variable_decl_assignment" => {
            children_of(node).any(|child| child.kind() == "=")
        }
        "subroutine_call" | "function_subroutine_call" => true,
        // All forms of lvalue and instance, including gates and UDPs.
        kind => kind.ends_with("_lvalue") || kind.ends_with("_instantiation"),
    }
}

/// Collect names with only plain module-scope zero assignments. Other lvalues,
/// initializers, instance connections and subroutine arguments stay ambiguous.
pub(super) fn zero_driven(module: Node, src: &[u8]) -> BTreeSet<String> {
    if module.has_error() {
        return BTreeSet::new();
    }

    let mut names = BTreeMap::new();
    let mut pending = vec![(module, true)];
    let mut guard_depth = 0_usize;
    let mut cursor = module.walk();
    while let Some((node, direct)) = pending.pop() {
        // The grammar emits preprocessing directives as siblings of
        // the items they guard. Neither branch can prove a tie-off.
        if node.kind() == "conditional_compilation_directive" {
            match node.child(0).map(|n| n.kind()) {
                Some("`ifdef" | "`ifndef") => guard_depth += 1,
                Some("`endif") => guard_depth = guard_depth.saturating_sub(1),
                _ => {}
            }
            continue;
        }
        // Only a plain continuous assignment in the module can prove zero.
        let plain = direct
            && match node.kind() {
                "module_item" | "list_of_net_assignments" => true,
                "continuous_assign" => node.named_child_count() == 1,
                _ => node == module,
            };
        let zero = direct
            && node.kind() == "net_assignment"
            && node
                .named_child(1)
                .is_some_and(|rhs| is_zero_expression(rhs, src));
        let start = pending.len();
        for driver in node.children(&mut cursor).filter(|n| n.child_count() > 0) {
            if !driver_use(driver) {
                pending.push((driver, plain));
                continue;
            }
            // All identifiers under the outermost driver share its ambiguity.
            let zero = zero.then(|| identifier(text_of(driver, src)));
            for node in walk(driver, |_, _| true) {
                match node.kind() {
                    // Without the child interface, any pin might be connected.
                    ".*" => return BTreeSet::new(),
                    "simple_identifier" | "escaped_identifier" => {
                        let name = identifier(text_of(node, src));
                        if zero != Some(name) {
                            names.insert(name, false);
                        } else if guard_depth == 0 {
                            names.entry(name).or_insert(true);
                        }
                    }
                    _ => {}
                }
            }
        }
        // Visit directives and assignments in source order.
        pending[start..].reverse();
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
fn is_declaration_prefix(node: Node) -> bool {
    match node.kind() {
        "port_declaration"
        | "parameter_declaration"
        | "attribute_instance"
        | "one_line_comment"
        | "block_comment" => true,
        "net_declaration" | "data_declaration" => signal_kind_of(node).is_some(),
        "module_item" => node
            .named_children(&mut node.walk())
            .all(is_declaration_prefix),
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
    let body_end = children_of(module)
        .find(|node| node.kind() == "endmodule")
        .map_or_else(|| module.end_byte(), |node| node.start_byte());
    let mut body_start = header.end_byte();
    for child in children_of(module) {
        if child.end_byte() <= header.end_byte() {
            continue;
        }
        if child.kind() == "endmodule" || !is_declaration_prefix(child) {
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
