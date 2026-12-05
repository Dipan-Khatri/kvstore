//! Command replies and how they are printed on STDOUT.
//!
//! Every command prints at least one line so a driver piping commands in can
//! pair each command with its output. A missing value ("nil") prints as an
//! empty line.

/// The result of executing one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Success with nothing else to report (`OK`).
    Ok,
    /// A missing value; printed as an empty line.
    Nil,
    /// An integer result.
    Int(i64),
    /// A single string value.
    Bulk(String),
    /// Several values, printed one per line.
    Array(Vec<Reply>),
    /// An error message (already prefixed with `ERR` or `WRONGTYPE`).
    Error(String),
}

impl Reply {
    /// Convenience constructor for `ERR ...` errors.
    pub fn err(msg: impl AsRef<str>) -> Self {
        Self::Error(format!("ERR {}", msg.as_ref()))
    }

    /// Renders the reply as the lines written to STDOUT.
    pub fn render(&self) -> Vec<String> {
        match self {
            Self::Ok => vec!["OK".to_string()],
            Self::Nil => vec![String::new()],
            Self::Int(n) => vec![n.to_string()],
            Self::Bulk(s) | Self::Error(s) => vec![s.clone()],
            Self::Array(items) if items.is_empty() => vec!["(empty)".to_string()],
            Self::Array(items) => items.iter().flat_map(Reply::render).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_each_variant() {
        assert_eq!(Reply::Ok.render(), ["OK"]);
        assert_eq!(Reply::Nil.render(), [""]);
        assert_eq!(Reply::Int(-2).render(), ["-2"]);
        assert_eq!(Reply::Bulk("v".into()).render(), ["v"]);
        assert_eq!(Reply::err("boom").render(), ["ERR boom"]);
        assert_eq!(Reply::Array(vec![]).render(), ["(empty)"]);
        assert_eq!(
            Reply::Array(vec![Reply::Bulk("a".into()), Reply::Nil]).render(),
            ["a", ""]
        );
    }
}
