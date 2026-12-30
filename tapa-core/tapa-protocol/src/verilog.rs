//! Verilog port and register declarations shared by RTL generation and simulation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::iter::Peekable;

/// Pair each token with the unconsumed suffix. Keep strings, comments
/// and escaped identifiers intact. A numeric base stays with its digits
/// and a compiler directive keeps its prefix.
pub fn words(mut text: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        text = text.trim_ascii_start();
        let first = text.chars().next()?;
        let separator =
            |ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '$' | '\'' | '`');
        let end = match first {
            '\\' => text.find(|ch: char| ch.is_ascii_whitespace()),
            '/' if text.starts_with("//") => text.find(['\r', '\n']),
            '/' if text.starts_with("/*") => text[2..].find("*/").map(|i| i + 4),
            '"' => {
                let mut chars = text[1..].chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
                Some(text.len() - chars.as_str().len())
            }
            ch if separator(ch) => Some(ch.len_utf8()),
            _ => text.find(separator),
        };
        let (word, rest) = text.split_at(end.unwrap_or(text.len()));
        text = rest;
        Some((word, rest))
    })
}

/// Each module name and the source between that name and `endmodule`.
/// Keep HLS register comments. Ignore keywords in macro definitions,
/// comments, strings and escaped names.
pub fn modules(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut tokens = declaration_tokens(text, |_| {});
    std::iter::from_fn(move || {
        tokens.find(|(word, _)| matches!(*word, "module" | "macromodule"))?;
        let (name, body) = tokens.find(|(word, _)| !matches!(*word, "automatic" | "static"))?;
        let end = tokens
            .find(|(word, _)| *word == "endmodule")
            .map_or(body.len(), |(word, tail)| {
                body.len() - word.len() - tail.len()
            });
        Some((name.strip_prefix('\\').unwrap_or(name), &body[..end]))
    })
}

/// Digit separators do not affect the value of an unsigned literal.
pub(crate) fn digits(word: &str) -> std::borrow::Cow<'_, str> {
    if word.contains('_') {
        word.replace('_', "").into()
    } else {
        word.into()
    }
}

/// Arithmetic shares a width across parentheses. A later operand can
/// widen a product, but the argument to `$clog2` is self-determined.
/// Accept only intermediates that fit the width guaranteed by operands.
fn expression<'a>(
    words: &mut Peekable<impl Iterator<Item = &'a str>>,
    parameters: &Parameters<'_>,
    storage: Option<&[&str]>,
) -> Option<(u64, u32)> {
    type Op = fn(i32, i32) -> Option<i32>;
    const LEVELS: [[(&str, Op); 2]; 2] = [
        [("*", i32::checked_mul), ("/", i32::checked_div)],
        [("+", i32::checked_add), ("-", i32::checked_sub)],
    ];
    // A bare signed declaration uses the high bit of the inferred width.
    let signed = storage == Some(&["signed"]);
    let (mut available, mut needed) = (0, 0);
    let mut groups = Vec::new();
    let mut pending: [Option<(i32, Op)>; 2] = [None; 2];
    'atom: loop {
        let _ = words.next_if_eq(&"+");
        let clog2 = words.next_if_eq(&"$clog2").is_some();
        if clog2 || words.peek() == Some(&"(") {
            words.next_if_eq(&"(")?;
            if clog2 {
                // The call itself yields a 32-bit integer, enough for every
                // checked operation in the caller. Only its argument can wrap.
                (available, needed) = (0, 0);
            }
            groups.push((pending, clog2));
            pending = [None; 2];
            continue;
        }
        let word = words.next()?;
        let (mut value, bits) = if let Some(name) = identifier(word) {
            let &(value, bits) = parameters.0.get(name)?;
            (u64::from(value), bits.saturating_sub(u32::from(signed)))
        } else {
            literal(word, words, storage)?
        };
        available = available.max(bits);
        needed = needed.max(value.bit_width());
        loop {
            // Fold products before sums. Save the pending operations only
            // for parentheses, keeping flat ranges allocation-free.
            for (slot, level) in pending.iter_mut().zip(LEVELS) {
                if let Some((lhs, op)) = slot.take() {
                    value = u64::try_from(op(lhs, i32::try_from(value).ok()?)?).ok()?;
                    needed = needed.max(value.bit_width());
                }
                if let Some((_, op)) = level
                    .into_iter()
                    .find(|(symbol, _)| words.next_if_eq(symbol).is_some())
                {
                    *slot = Some((i32::try_from(value).ok()?, op));
                    continue 'atom;
                }
            }
            let Some((outer, clog2)) = groups.pop() else {
                return (needed <= available).then_some((value, available));
            };
            words.next_if_eq(&")")?;
            if clog2 {
                if needed > available {
                    return None;
                }
                (available, needed) = (31, 0);
                value = u64::from(u32::try_from(value).ok()?.saturating_sub(1).bit_width());
            }
            pending = outer;
        }
    }
}

fn identifier(word: &str) -> Option<&str> {
    word.strip_prefix('\\')
        .map(str::trim_ascii_end)
        .or_else(|| {
            word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                .then_some(word)
        })
}

/// Separate the shared type from the complete list of packed dimensions.
fn split_type<'a>(ty: &'a [&'a str]) -> (&'a [&'a str], &'a [&'a str]) {
    ty.split_at(ty.iter().position(|&t| t == "[").unwrap_or(ty.len()))
}

/// Number of bits in a sequence of packed bit-vector ranges. A scalar
/// has zero ranges and occupies one bit. All bounds must be resolvable.
fn packed_width<'a>(
    tokens: impl Iterator<Item = &'a str>,
    parameters: &Parameters<'_>,
) -> Option<u64> {
    let mut words = tokens.peekable();
    let mut product = 1u64;
    while words.next_if_eq(&"[").is_some() {
        let msb = expression(&mut words, parameters, None)?.0;
        words.next_if_eq(&":")?;
        let lsb = expression(&mut words, parameters, None)?.0;
        words.next_if_eq(&"]")?;
        product = product.checked_mul(msb.abs_diff(lsb).checked_add(1)?)?;
    }
    words.next().is_none().then_some(product)
}

fn after_macro(mut line: &str) -> usize {
    while let Some((part, rest)) = line.split_once('\n') {
        if !part.trim_end_matches('\r').ends_with('\\') {
            return rest.len();
        }
        line = rest;
    }
    0
}

fn declaration_tokens<'src>(
    text: &'src str,
    mut comment: impl FnMut(&'src str),
) -> impl Iterator<Item = (&'src str, &'src str)> {
    let mut limit = text.len();
    words(text).filter(move |&(word, tail)| {
        match word {
            _ if tail.len() >= limit => {}
            _ if word.starts_with("//") || word.starts_with("/*") => comment(word),
            "`define" => limit = after_macro(tail),
            _ => return true,
        }
        false
    })
}

/// Tokens outside comments and macro definitions. Keep string literals
/// and escaped names whole. This does not expand macro invocations.
pub fn declaration_words(text: &str) -> impl Iterator<Item = &str> {
    declaration_tokens(text, |_| {}).map(|(word, _)| word)
}

// A typedef or a packed aggregate can make each element wider than one bit.
const BIT_QUALIFIERS: &[&str] = &[
    "wire", "tri", "tri0", "tri1", "wand", "wor", "triand", "trior", "supply0", "supply1", "uwire",
    "trireg", "var", "reg", "logic", "bit", "signed", "unsigned",
];

const PORT_KINDS: &[&str] = &["input", "output", "inout"];
const PARAMETER_KINDS: &[&str] = &["parameter", "localparam"];

/// Remember names from conditional port declarations without assuming
/// which branch is active. The width cannot come from another pin.
fn conditional_port<'a>(kind: &mut &'a str, word: &'a str, next: &str) -> bool {
    match word {
        _ if PORT_KINDS.contains(&word) => *kind = word,
        ";" | ")" => *kind = "",
        _ => {
            return PORT_KINDS.contains(kind)
                && !BIT_QUALIFIERS.contains(&word)
                && matches!(
                    next,
                    "," | ";" | ")" | "`else" | "`endif" | "`elsif" | "=" | "["
                )
                && identifier(word).is_some();
        }
    }
    false
}

/// A bare `generate` region shares the enclosing scope. A conditional
/// generate can own just one declaration without a `begin` block, so
/// admit a declaration only at a module item or parameter-list boundary.
fn declarations<'src, E>(
    tokens: impl Iterator<Item = (&'src str, &'src str)>,
    mut parameter: impl FnMut(&'src str, &str, &[&str], &[&str]) -> Result<(), E>,
    mut conditional_name: impl FnMut(&'src str),
    mut port: impl FnMut(&'src str, &str, Option<&[&'src str]>),
) -> Result<(), E> {
    let mut tokens = tokens.peekable();
    let (mut depth, mut conditional, mut nested) = (0usize, 0usize, 0usize);
    let (mut start, mut header, mut kind) = (true, true, "");
    let mut guard = "";
    let mut field = Vec::<&str>::new();
    let (mut declarator, mut assigned) = (None, false);
    loop {
        // A new declaration or EOF can interrupt a field. Consume its name
        // before clearing the tokens, without trusting a partial initializer.
        let (word, _) = tokens.next().unwrap_or_default();
        let complete = matches!(word, ";" | "," | ")");
        let begins = start && (PORT_KINDS.contains(&word) || PARAMETER_KINDS.contains(&word));
        let at_module_scope = conditional == 0 && depth == 0 && nested == 0;
        if word.is_empty() || at_module_scope && (complete || begins) {
            // A leading packed dimension applies to every name in
            // the group. A trailing array dimension belongs to one
            // name and has no scalar initializer to bind.
            if let Some(index) = declarator.take() {
                let (ty, rest) = field.split_at(index);
                let (name, rhs) = rest.split_first().expect("declarator in field");
                let name = name.strip_prefix('\\').unwrap_or(name);
                if PARAMETER_KINDS.contains(&kind) {
                    let expr = rhs.strip_prefix(&["="]).unwrap_or_default();
                    parameter(name, kind, ty, if complete { expr } else { &[] })?;
                } else {
                    let scalar = complete && kind != "header" && !rhs.starts_with(&["["]);
                    port(name, kind, scalar.then_some(ty));
                }
                field.truncate(index);
            }
            assigned = false;
            start = word == ";" || header && word == ",";
            header &= word != ";";
            if word != "," {
                kind = if complete { "" } else { word };
                field.clear();
            }
            if word.is_empty() {
                return Ok(());
            }
            continue;
        }
        match word {
            "`ifdef" | "`ifndef" => {
                if conditional == 0 {
                    guard = kind;
                    if !kind.is_empty() {
                        field.push(word);
                    }
                }
                conditional += 1;
            }
            "`endif" => conditional = conditional.saturating_sub(1),
            _ if conditional > 0 && depth == 0 => {
                let (next, rest) = tokens.peek().copied().unwrap_or_default();
                let name = word.strip_prefix('\\').unwrap_or(word);
                if conditional_port(&mut guard, word, next) {
                    port(name, guard, None);
                }
                if next == "[" || next == "=" && !rest.starts_with('=') {
                    conditional_name(name);
                }
            }
            _ if conditional > 0 => {}
            "begin" | "task" | "function" | "case" | "casez" | "casex" | "fork" | "class"
            | "specify" => depth += 1,
            "end" | "endtask" | "endfunction" | "endcase" | "join" | "join_any" | "join_none"
            | "endclass" | "endspecify" => {
                depth = depth.saturating_sub(1);
                if tokens.next_if(|&(t, _)| t == ":").is_some() {
                    tokens.next();
                }
                start = true;
            }
            _ if depth != 0 => {}
            "generate" | "endgenerate" => start = true,
            "#" if header && tokens.next_if(|&(t, _)| t == "(").is_some() => {
                kind = "parameter";
                start = true;
            }
            "(" if start && tokens.next_if(|&(t, _)| t == "*").is_some() => {
                while let Some((t, _)) = tokens.next() {
                    if t == "*" && tokens.next_if(|&(t, _)| t == ")").is_some() {
                        break;
                    }
                }
            }
            "(" if header && kind.is_empty() => {
                // A direction keyword starts an ANSI declaration. Otherwise
                // this field reserves its position in a non-ANSI port list.
                kind = "header";
                start = true;
            }
            _ if kind.is_empty() => start = false,
            _ => {
                match word {
                    "(" | "[" | "{" => nested += 1,
                    ")" | "]" | "}" => nested = nested.saturating_sub(1),
                    "=" if nested == 0 => assigned = true,
                    _ if nested == 0 && !assigned => declarator = Some(field.len()),
                    _ => {}
                }
                start = false;
                field.push(word);
            }
        }
    }
}

/// Earlier defaults in this module, with the nonnegative precision each
/// declaration guarantees for later expressions.
#[derive(Default)]
pub struct Parameters<'s>(HashMap<&'s str, (u32, u32)>);

impl<'s> Parameters<'s> {
    /// Resolve each (name, declared type, default expression) in source order.
    pub fn new<'d>(definitions: impl Iterator<Item = (&'s str, &'d str, &'d str)>) -> Self {
        let mut values = Self(HashMap::with_capacity(definitions.size_hint().0));
        for (name, ty, expr) in definitions {
            let ty = declaration_words(ty).collect::<Vec<_>>();
            values.define(name, &ty, declaration_words(expr));
        }
        values
    }

    fn define<'a>(&mut self, name: &'s str, ty: &[&str], expr: impl Iterator<Item = &'a str>) {
        if let Some(value) = constant(ty, expr, self) {
            self.0.insert(name, value);
        }
    }

    /// A known default value before any instance overrides.
    pub fn get(&self, name: &str) -> Option<u32> {
        Some(self.0.get(name)?.0)
    }

    /// Multiply all packed dimensions of a bit vector.
    pub fn packed_width(&self, ranges: &str) -> Option<u64> {
        packed_width(declaration_words(ranges), self)
    }
}

// Exclude both truncation and a sign change. Keep enough precision for
// every later 32-bit operation, even when the default happens to be zero.
fn fits(value: u32, width: u64, signed: bool) -> Option<(u32, u32)> {
    let bits = width.checked_sub(u64::from(signed))?.min(32) as u32;
    (width != 0 && value.bit_width() <= bits).then_some((value, bits))
}

fn constant<'a>(
    ty: &[&str],
    expr: impl Iterator<Item = &'a str>,
    parameters: &Parameters<'_>,
) -> Option<(u32, u32)> {
    let mut words = expr.peekable();
    let (value, bits) = expression(&mut words, parameters, Some(ty))?;
    let value = u32::try_from(value).ok()?;
    if words.next().is_some() {
        return None;
    }
    let (base, dimensions) = split_type(ty);
    let (base, sign) = match base {
        [base @ .., "signed"] => (base, Some(true)),
        [base @ .., "unsigned"] => (base, Some(false)),
        _ => (base, None),
    };
    let (bits, signed) = match base {
        [] if dimensions.is_empty() => return Some((value, bits)),
        [] | ["bit" | "reg" | "logic"] => (1, false),
        ["int" | "integer"] => (32, true),
        ["byte"] => (8, true),
        ["shortint"] => (16, true),
        ["longint"] => (64, true),
        ["time"] => (64, false),
        _ => return None,
    };
    let width = if dimensions.is_empty() {
        bits
    } else {
        packed_width(dimensions.iter().copied(), parameters)?
    };
    fits(value, width, sign.unwrap_or(signed))
}

/// Value and guaranteed nonnegative bits. A based literal may span tokens.
fn literal<'a>(
    word: &str,
    rest: &mut Peekable<impl Iterator<Item = &'a str>>,
    storage: Option<&[&str]>,
) -> Option<(u64, u32)> {
    let (size, base) = if let Some(pair) = word.split_once('\'') {
        pair
    } else if let Some(base) = rest.next_if(|w| w.starts_with('\'')) {
        (word, &base[1..])
    } else {
        let value: u64 = digits(word).parse().ok()?;
        if storage.is_some() {
            i32::try_from(value).ok()?;
        }
        return Some((value, value.bit_width().max(31)));
    };
    let width = if size.is_empty() {
        32
    } else {
        digits(size).parse().ok()?
    };
    let unsigned = base.strip_prefix(['s', 'S']).unwrap_or(base);
    let radix = match unsigned.as_bytes().first()?.to_ascii_lowercase() {
        b'h' => 16,
        b'd' => 10,
        b'o' => 8,
        b'b' => 2,
        _ => return None,
    };
    let body = if unsigned.len() == 1 {
        rest.next()?
    } else {
        &unsigned[1..]
    };
    let value = u32::from_str_radix(&digits(body), radix).ok()?;
    fits(value, width, unsigned != base)?;
    let bits = width - u64::from(storage == Some(&["signed"]) || unsigned != base);
    Some((u64::from(value), bits.min(32) as u32))
}

fn register_name(word: &str) -> Option<&str> {
    let (prefix, rest) = word.split_at_checked("addr_".len())?;
    if !prefix.eq_ignore_ascii_case("addr_") {
        return None;
    }
    let name = rest.strip_suffix("_0")?;
    Some(match name.rsplit_once('_') {
        Some((base, tag)) if tag.eq_ignore_ascii_case("data") => base,
        _ => name,
    })
}

pub(crate) fn declared_registers<'src>(
    text: &'src str,
    scope: &str,
    comment: impl FnMut(&'src str),
) -> Result<BTreeMap<String, u32>, String> {
    let unresolved = |word: &str| format!("cannot resolve address of control register `{word}`");
    let mut map = BTreeMap::new();
    let mut conditional = Vec::new();
    let mut declared = BTreeSet::new();
    declarations(
        // A single module can have a register table in its preamble.
        // Only declarations inside the module define this slave's registers.
        declaration_tokens(text, comment)
            .filter(|(word, _)| scope.as_bytes().subslice_range(word.as_bytes()).is_some()),
        |word, kind, ty, expr| {
            let Some(name) = register_name(word) else {
                return Ok(());
            };
            if kind != "localparam" {
                return Err(unresolved(word));
            }
            let offset = constant(ty, expr.iter().copied(), &Parameters::default())
                .ok_or_else(|| unresolved(word))?
                .0;
            declared.insert(word);
            if let Some(prev) = map
                .insert(name.to_lowercase(), offset)
                .filter(|&prev| prev != offset)
            {
                return Err(format!(
                    "conflicting addresses for control register `{word}` ({prev:#x} and {offset:#x})"
                ));
            }
            Ok(())
        },
        |name| conditional.push(name),
        |_, _, _| {},
    )?;
    // Fold case and the DATA suffix only for binding. Another spelling
    // can be enabled independently, even when the folded names agree.
    for word in conditional {
        if register_name(word).is_some() && !declared.contains(word) {
            return Err(unresolved(word));
        }
    }
    Ok(map)
}

/// A Verilog port as listed in the header or declared in the body.
/// Conditional ports and unpacked arrays have no proven width.
#[derive(Clone, Copy)]
pub struct Port<'src> {
    /// A bare header entry reserves a place for a later declaration.
    pub header_only: bool,
    pub direction: Option<crate::PortDir>,
    dimensions: Option<&'src str>,
}

impl<'src> Port<'src> {
    fn dimensions(text: &'src str, ty: &[&str]) -> Option<&'src str> {
        let (base, ranges) = split_type(ty);
        if !base.iter().all(|word| BIT_QUALIFIERS.contains(word)) {
            return None;
        }
        match ranges {
            [] => Some(""),
            [first, .., last] => {
                Some(&text[text.substr_range(first)?.start..text.substr_range(last)?.end])
            }
            [_] => None,
        }
    }

    /// A symbolic packed bound need not hide the direction. A conditional
    /// or macro in the type can change even an inherited ANSI direction.
    #[must_use]
    pub fn declared_direction(self) -> Option<crate::PortDir> {
        self.dimensions.and(self.direction)
    }

    /// Use module defaults for symbolic bounds. Both endpoints must be known.
    pub fn bits(self, parameters: &Parameters<'_>) -> Option<usize> {
        usize::try_from(parameters.packed_width(self.dimensions?)?).ok()
    }
}

/// Visit ports in source order. A bare non-ANSI name reserves its
/// position. The body supplies its direction and packed dimensions.
pub fn module_interface<'src>(
    text: &'src str,
    mut port: impl FnMut(&'src str, Port<'src>),
) -> Parameters<'src> {
    let mut values = Parameters::default();
    let Ok(()) = declarations(
        declaration_tokens(text, |_| {}),
        |name, _, ty, expr| {
            values.define(name, ty, expr.iter().copied());
            Ok::<_, std::convert::Infallible>(())
        },
        |_| {},
        |name, kind, ty| {
            let direction = match kind {
                "input" => Some(crate::PortDir::Input),
                "output" => Some(crate::PortDir::Output),
                _ => None,
            };
            port(
                name,
                Port {
                    header_only: kind == "header",
                    direction,
                    dimensions: ty.and_then(|ty| Port::dimensions(text, ty)),
                },
            );
        },
    );
    values
}
