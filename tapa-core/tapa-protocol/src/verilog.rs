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
