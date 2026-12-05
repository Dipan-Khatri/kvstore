//! Tokenising command lines and encoding log records.
//!
//! The same grammar is used for user input on STDIN and for records in the
//! append-only log, so anything the encoder writes the tokenizer can read
//! back unchanged:
//!
//! * tokens are separated by whitespace;
//! * `"double quoted"` tokens may contain spaces and the escapes
//!   `\"`, `\\`, `\n`, `\r`, `\t`;
//! * `'single quoted'` tokens are taken literally;
//! * `""` is an empty token (used by `RANGE "" c`).

use std::fmt;

/// Errors produced while tokenising a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// A quoted token was never closed.
    UnterminatedQuote,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnterminatedQuote => write!(f, "unterminated quoted string"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Splits `line` into tokens, honouring quotes and escapes.
pub fn tokenize(line: &str) -> Result<Vec<String>, ParseError> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();

    // Each pass of the loop skips leading whitespace, then reads one token:
    // either a quoted string (up to the matching quote, decoding escapes in
    // double quotes) or a bare word (up to the next whitespace).
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };

        let mut token = String::new();
        if first == '"' || first == '\'' {
            chars.next();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == first {
                    closed = true;
                    break;
                }
                if ch == '\\' && first == '"' {
                    match chars.next() {
                        Some('n') => token.push('\n'),
                        Some('r') => token.push('\r'),
                        Some('t') => token.push('\t'),
                        Some(other) => token.push(other),
                        None => return Err(ParseError::UnterminatedQuote),
                    }
                } else {
                    token.push(ch);
                }
            }
            if !closed {
                return Err(ParseError::UnterminatedQuote);
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                token.push(ch);
                chars.next();
            }
        }
        tokens.push(token);
    }

    Ok(tokens)
}

/// Whether a token can be written without quotes and still round-trip.
fn is_bare(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| !c.is_whitespace() && c != '"' && c != '\'' && c != '\\')
}

/// Encodes a single token, quoting and escaping it when necessary.
pub fn encode_token(token: &str) -> String {
    if is_bare(token) {
        return token.to_string();
    }
    let mut out = String::with_capacity(token.len() + 2);
    out.push('"');
    for ch in token.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Encodes a whole record as a single line (without the trailing newline).
pub fn encode(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| encode_token(t))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(line: &str) -> Vec<String> {
        tokenize(line).unwrap()
    }

    #[test]
    fn splits_on_whitespace() {
        assert_eq!(toks("  SET  key   value "), ["SET", "key", "value"]);
        assert_eq!(toks("GET k\r"), ["GET", "k"]);
        assert_eq!(toks("   "), Vec::<String>::new());
    }

    #[test]
    fn handles_quotes() {
        assert_eq!(toks(r#"SET k "hello world""#), ["SET", "k", "hello world"]);
        assert_eq!(toks(r#"RANGE "" c"#), ["RANGE", "", "c"]);
        assert_eq!(toks(r"SET k 'a \n b'"), ["SET", "k", r"a \n b"]);
        assert_eq!(toks(r#"SET k "a\"b\\c\nd""#), ["SET", "k", "a\"b\\c\nd"]);
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert_eq!(
            tokenize(r#"SET k "oops"#),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(tokenize("SET k 'oops"), Err(ParseError::UnterminatedQuote));
    }

    #[test]
    fn encode_round_trips() {
        let cases: Vec<Vec<String>> = vec![
            vec!["SET".into(), "plain".into(), "value".into()],
            vec!["SET".into(), "sp ace".into(), String::new()],
            vec!["SET".into(), "q\"uote".into(), "back\\slash".into()],
            vec!["SET".into(), "new\nline\ttab\r".into(), "'single'".into()],
            vec!["SET".into(), "ünïcødé".into(), "🦀".into()],
        ];
        for case in cases {
            let line = encode(&case);
            assert!(!line.contains('\n'), "encoded record must be one line");
            assert_eq!(tokenize(&line).unwrap(), case);
        }
    }
}
