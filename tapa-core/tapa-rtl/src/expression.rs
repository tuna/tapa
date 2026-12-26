//! Source of Verilog parameter and range expressions.

/// Verilog source with required whitespace, including escaped-name terminators.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Expression(pub(crate) Box<str>);

impl Expression {
    /// Borrow the source including any required separator.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Expression {
    /// Drop whitespace only where joining the tokens preserves their meaning.
    fn from(input: &str) -> Self {
        let input = input.trim();
        let mut source = String::with_capacity(input.len());
        for (word, rest) in tapa_protocol::verilog::words(input) {
            source.push_str(word);
            let next = rest.trim_ascii_start();
            if word.starts_with("//") {
                // Even a final comment must end before the enclosing delimiter.
                source.push('\n');
            } else if word.starts_with('\\') || next.len() < rest.len() && needs_space(word, next) {
                source.push(' ');
            }
        }
        Self(source.into_boxed_str())
    }
}

// A space can distinguish two bitwise ORs from a single logical OR.
fn needs_space(word: &str, rest: &str) -> bool {
    if word.starts_with("/*") || rest.is_empty() {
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
    fn expression_separators_preserve_verilog_tokens() {
        for (input, expected) in [
            (" WIDTH - 1 : 0 ", "WIDTH-1:0"),
            (r#"MODE == "a  b:c-d \" e""#, r#"MODE=="a  b:c-d \" e""#),
            (r"\W[0] - 1", r"\W[0] -1"),
            ("(a | |b) // end", "(a| |b)// end\n"),
            ("", ""),
        ] {
            assert_eq!(Expression::from(input).as_str(), expected);
        }
    }
}
