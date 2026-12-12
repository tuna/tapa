//! Token-level expression types for Verilog parameter/range expressions.

/// An expression is a sequence of tokens.
pub type Expression = Vec<String>;

/// Whitespace terminates an escaped identifier before the next token.
pub(crate) fn token_terminator(token: &str) -> &'static str {
    if token.starts_with('\\') {
        " "
    } else {
        ""
    }
}

/// Concatenate an expression's token representations back into source
/// text, keeping the mandatory whitespace after escaped identifiers.
#[must_use]
pub fn expression_source(expr: &Expression) -> String {
    let mut text = String::new();
    for token in expr {
        text.push_str(token);
        text.push_str(token_terminator(token));
    }
    text
}

/// Evaluate an expression as a plain unsigned integer, when it is one.
/// Returns `None` for anything symbolic (`WIDTH-1`, parameters, ...).
#[must_use]
pub fn expression_as_u32(expr: &Expression) -> Option<u32> {
    expression_source(expr).parse().ok()
}

/// Parse a width expression string like `"31:0"` or `"WIDTH-1:0"` into tokens.
///
/// Split on operators and whitespace outside a quoted string or escaped
/// identifier. Punctuation in either belongs to the token itself.
pub fn tokenize_expression(input: &str) -> Expression {
    let separator = |ch: char| {
        ch.is_ascii_whitespace()
            || matches!(
                ch,
                ':' | '+' | '-' | '*' | '/' | '(' | ')' | '[' | ']' | '"' | '\\'
            )
    };
    let mut tokens = Vec::new();
    let mut chars = input.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_whitespace() {
            continue;
        }
        let mut token = String::from(ch);
        match ch {
            '\\' => token.extend(chars.by_ref().take_while(|c| !c.is_ascii_whitespace())),
            '"' => {
                while let Some(next) = chars.next() {
                    token.push(next);
                    match next {
                        '\\' => token.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            _ if !separator(ch) => {
                while let Some(next) = chars.next_if(|&c| !separator(c)) {
                    token.push(next);
                }
            }
            _ => {}
        }
        tokens.push(token);
    }
    tokens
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
