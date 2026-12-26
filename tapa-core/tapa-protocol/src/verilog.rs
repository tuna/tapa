//! Verilog port declarations shared by RTL generation and simulation.

/// Iterate Verilog interface tokens paired with the unconsumed suffix.
/// The caller chooses which operators to split. Both readers preserve
/// escaped identifiers, comments and strings as indivisible tokens.
pub fn tokens(
    mut text: &str,
    separate: impl Fn(char) -> bool,
) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        text = text.trim_ascii_start();
        let first = text.chars().next()?;
        let separator =
            |ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '"' | '\\') || separate(ch);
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

/// Separate identifiers from punctuation. Keep a base and its digits
/// together in numeric literals, and keep the prefix on compiler directives.
pub fn words(text: &str) -> impl Iterator<Item = (&str, &str)> {
    tokens(text, |c| {
        !c.is_ascii_alphanumeric() && !matches!(c, '_' | '$' | '\'' | '`')
    })
}

/// Each module name and the source between that name and `endmodule`.
/// Keep comments in the body for HLS register descriptions, but never
/// interpret a keyword inside a comment, string or escaped identifier.
pub fn modules(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut tokens = words(text);
    std::iter::from_fn(move || {
        tokens.find(|(word, _)| *word == "module")?;
        let (name, body) = tokens
            .find(|(word, _)| !word.starts_with('/') && !matches!(*word, "automatic" | "static"))?;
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

/// Read one packed range endpoint. HLS uses a decimal literal or a
/// parameter, optionally minus one. Leave the delimiter for the caller
/// to check so a prefix of an opaque expression cannot supply a width.
pub fn port_bound<'a>(
    words: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
    parameter: impl FnOnce(&str) -> Option<u32>,
) -> Option<u64> {
    let mut open = 0usize;
    while words.next_if_eq(&"(").is_some() {
        open += 1;
    }
    let _ = words.next_if_eq(&"+");
    let word = words.next()?;
    let mut value = if word.as_bytes().first()?.is_ascii_digit() {
        digits(word).parse().ok()?
    } else {
        u64::from(parameter(
            word.strip_prefix('\\').map_or(word, str::trim_ascii_end),
        )?)
    };
    let mut adjusted = false;
    loop {
        if !adjusted && words.next_if_eq(&"-").is_some() {
            if words.next()? != "1" {
                return None;
            }
            value = value.checked_sub(1)?;
            adjusted = true;
        } else if open != 0 {
            words.next_if_eq(&")")?;
            open -= 1;
        } else {
            return Some(value);
        }
    }
}

/// Keep possible register names from conditional compilation so an
/// alias or a stale comment cannot supply a missing address.
pub(crate) enum Parameter<'a> {
    Declared(&'a str, Option<u32>),
    Conditional(&'a str),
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

/// A bare `generate` region shares the enclosing scope. A conditional
/// generate can own just one declaration without a `begin` block, so
/// admit a declaration only at a module item or parameter-list boundary.
fn parameters(
    text: &str,
    value: fn(&str, &[&str], &[&str]) -> Option<u32>,
) -> impl Iterator<Item = Parameter<'_>> {
    let mut tokens = words(text)
        .filter(|(w, _)| !w.starts_with("//") && !w.starts_with("/*"))
        .peekable();
    let (mut depth, mut conditional, mut nested) = (0usize, 0usize, 0usize);
    let (mut start, mut header, mut kind) = (true, true, "");
    let mut field = Vec::<&str>::new();
    let (mut declarator, mut assigned) = (None, false);
    std::iter::from_fn(move || loop {
        let (word, tail) = tokens.next()?;
        match word {
            "`define" => {
                let end = after_macro(tail);
                while tokens.next_if(|&(_, rest)| rest.len() >= end).is_some() {}
            }
            "`ifdef" | "`ifndef" => {
                if !kind.is_empty() {
                    field.push(word);
                }
                conditional += 1;
            }
            "`endif" => conditional = conditional.saturating_sub(1),
            _ if conditional > 0 => {
                if depth == 0
                    && tokens.peek().is_some_and(|&(next, rest)| {
                        next == "[" || next == "=" && !rest.starts_with('=')
                    })
                {
                    return Some(Parameter::Conditional(
                        word.strip_prefix('\\').unwrap_or(word),
                    ));
                }
            }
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
            "localparam" | "parameter" if start => {
                kind = word;
                start = false;
                field.clear();
            }
            ";" | "," | ")" if nested == 0 => {
                // A leading packed dimension applies to every name in
                // the group. A trailing array dimension belongs to one
                // name and has no scalar initializer to bind.
                let result = declarator.take().map(|index: usize| {
                    let name = field[index];
                    let expr = field[index + 1..].strip_prefix(&["="]).unwrap_or_default();
                    let entry = Parameter::Declared(
                        name.strip_prefix('\\').unwrap_or(name),
                        value(kind, &field[..index], expr),
                    );
                    field.truncate(index);
                    entry
                });
                assigned = false;
                start = word == ";" || header && word == ",";
                header &= word != ";";
                if word != "," {
                    kind = "";
                    field.clear();
                }
                if result.is_some() {
                    return result;
                }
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
    })
}

// A mathematically positive value can truncate or become negative when
// stored either in its literal or in the declaration's shared type.
fn fits(value: u32, width: u64, signed: bool) -> Option<u32> {
    (width > 0 && u64::from(value.bit_width() + u32::from(signed)) <= width).then_some(value)
}

fn stored(ty: &[&str], value: u32) -> Option<u32> {
    let (base, width) = match ty {
        [base @ .., "[", a, ":", b, "]"] => {
            let a = digits(a).parse::<u32>().ok()?;
            let b = digits(b).parse::<u32>().ok()?;
            (base, Some(u64::from(a.abs_diff(b)) + 1))
        }
        _ => (ty, None),
    };
    let (base, sign) = match base {
        [base @ .., "signed"] => (base, Some(true)),
        [base @ .., "unsigned"] => (base, Some(false)),
        _ => (base, None),
    };
    let (bits, signed) = match base {
        [] => (32, false),
        ["bit" | "reg" | "logic"] => (1, false),
        ["int" | "integer"] => (32, true),
        ["byte"] => (8, true),
        ["shortint"] => (16, true),
        ["longint"] => (64, true),
        ["time"] => (64, false),
        _ => return None,
    };
    fits(value, width.unwrap_or(bits), sign.unwrap_or(signed))
}

fn decimal(ty: &[&str], expr: &[&str]) -> Option<u32> {
    let mut words = expr.iter().copied().peekable();
    let value = u32::try_from(port_bound(&mut words, |_| None)?).ok()?;
    words.next().is_none().then_some(())?;
    stored(ty, fits(value, 32, true)?)
}

/// An address can be hexadecimal with an optional decimal displacement.
/// Limit arithmetic to nonnegative operands and results that fit in a
/// signed 32-bit word regardless of context sizing.
fn address(kind: &str, ty: &[&str], mut expr: &[&str]) -> Option<u32> {
    if kind != "localparam" {
        return None;
    }
    if !expr.iter().any(|word| word.contains('\'')) {
        return decimal(ty, expr);
    }
    while let ["(", inner @ .., ")"] = expr {
        expr = inner;
    }
    let mut span = expr.iter();
    let word = *span.next()?;
    let (size, base) = match word.split_once('\'') {
        Some(pair) => pair,
        None => (word, span.next()?.strip_prefix('\'')?),
    };
    let width = if size.is_empty() {
        32
    } else {
        digits(size).parse().ok()?
    };
    let unsigned = base.strip_prefix(['s', 'S']).unwrap_or(base);
    let hex = unsigned.strip_prefix(['h', 'H'])?;
    let hex = if hex.is_empty() { *span.next()? } else { hex };
    let value = u32::from_str_radix(&digits(hex), 16).ok()?;
    fits(value, width, unsigned != base || ty == ["signed"])?;
    let value = match span.as_slice() {
        [] => value,
        [op, rhs] => {
            let left = i32::try_from(value).ok()?;
            let right = digits(rhs).parse::<i32>().ok()?;
            let sum = match *op {
                "+" => left.checked_add(right)?,
                "-" => left.checked_sub(right)?,
                _ => return None,
            };
            u32::try_from(sum).ok()?
        }
        _ => return None,
    };
    stored(ty, value)
}

pub(crate) fn register_values(text: &str) -> impl Iterator<Item = Parameter<'_>> {
    parameters(text, address)
}
