//! Token-level expression types for Verilog parameter/range expressions.

/// An expression is a sequence of tokens, including required separators.
pub type Expression = Vec<String>;

/// Concatenate an expression's token representations back into source
/// text, keeping the mandatory whitespace after escaped identifiers.
#[must_use]
pub fn expression_source(expr: &Expression) -> String {
    crate::emit::expression(expr).to_string()
}

/// Evaluate an expression as a plain unsigned integer, when it is one.
/// Returns `None` for anything symbolic (`WIDTH-1`, parameters, ...).
#[must_use]
pub fn expression_as_u32(expr: &Expression) -> Option<u32> {
    match expr.as_slice() {
        [word] => word.parse().ok(),
        _ => expression_source(expr).parse().ok(),
    }
}

/// Parse a width expression string like `"31:0"` or `"WIDTH-1:0"` into tokens.
///
/// Keep quoted strings, escaped identifiers and comments intact. Drop
/// whitespace only where joining the tokens preserves their meaning.
pub fn tokenize_expression(input: &str) -> Expression {
    let separator = |ch: char| {
        ch.is_ascii_whitespace()
            || matches!(
                ch,
                ':' | '+' | '-' | '*' | '/' | '(' | ')' | '[' | ']' | '"' | '\\'
            )
    };
    let mut tokens = Vec::new();
    let mut text = input.trim();
    while let Some(first) = text.chars().next() {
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
            ch if separator(ch) => Some(1),
            _ => text.find(separator),
        };
        let (word, rest) = text.split_at(end.unwrap_or(text.len()));
        tokens.push(word.to_owned());
        text = rest.trim_ascii_start();
        if word.starts_with("//") {
            // Even a final comment must end before the enclosing delimiter.
            tokens.push("\n".into());
        } else if text.len() != rest.len() && needs_space(word, text) {
            tokens.push(" ".into());
        }
    }
    tokens
}

// The emitter terminates escaped identifiers. Elsewhere avoid fusing
// words or symbols, e.g. OR followed by reduction OR becoming logical OR.
fn needs_space(word: &str, rest: &str) -> bool {
    if word.starts_with('\\') || word.starts_with("/*") || rest.is_empty() {
        return false;
    }
    let a = word.as_bytes()[word.len() - 1];
    let b = rest.as_bytes()[0];
    let ident = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$');
    if ident(a) {
        return ident(b);
    }
    // Comment openers and the <+ operator recognized by Icarus are
    // absent from the grammar's literal tokens.
    let pair = [a, b];
    matches!(&pair, b"//" | b"/*" | b"<+")
        || std::str::from_utf8(&pair).is_ok_and(crate::parser::is_literal_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_range() {
        let tokens = tokenize_expression("31:0");
        assert_eq!(tokens, ["31", ":", "0"]);
    }

    #[test]
    fn identifier_in_range() {
        let tokens = tokenize_expression("WIDTH-1:0");
        assert_eq!(tokens, ["WIDTH", "-", "1", ":", "0"]);
    }

    #[test]
    fn string_literals_keep_their_text() {
        let source = r#"MODE == "a  b:c-d \" e""#;
        let tokens = tokenize_expression(source);
        assert_eq!(tokens, ["MODE", "==", r#""a  b:c-d \" e""#]);
        assert_eq!(
            expression_source(&tokenize_expression(r#""a b""#)),
            r#""a b""#
        );
    }

    #[test]
    fn empty_string() {
        assert!(tokenize_expression("").is_empty());
    }
}
