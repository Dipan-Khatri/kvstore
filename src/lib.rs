//! `kvstore` — a small persistent key-value store with a Redis-like CLI.
//!
//! * [`index`]  — the hand-written ordered in-memory index (no std maps).
//! * [`parser`] — tokenising command lines and encoding log records.
//! * [`log`]    — the append-only `data.db` log and crash recovery.
//! * [`db`]     — the engine: commands, data types, TTLs and transactions.
//! * [`reply`]  — command results and how they are printed.
//!
//! [`run_session`] drives the read–eval–print loop used by the binary.

pub mod db;
pub mod index;
pub mod log;
pub mod parser;
pub mod reply;

use std::io::{self, BufRead, Write};

pub use db::Database;
pub use reply::Reply;

/// File name of the append-only log, created in the working directory.
pub const DATA_FILE: &str = "data.db";

/// Reads commands line by line from `input`, executes them against `db` and
/// writes each reply to `output`, flushing after every command so a driver
/// piping commands in sees replies immediately. Stops at `EXIT`/`QUIT` or
/// end of input.
pub fn run_session<R: BufRead, W: Write>(
    db: &mut Database,
    input: R,
    output: &mut W,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        let tokens = match parser::tokenize(&line) {
            Ok(tokens) => tokens,
            Err(e) => {
                writeln!(output, "{}", Reply::err(e.to_string()).render()[0])?;
                output.flush()?;
                continue;
            }
        };
        let Some(name) = tokens.first() else {
            continue;
        };
        if name.eq_ignore_ascii_case("EXIT") || name.eq_ignore_ascii_case("QUIT") {
            break;
        }

        let reply = db
            .execute(&tokens)
            .unwrap_or_else(|e| Reply::err(format!("storage failure: {e}")));
        for out in reply.render() {
            writeln!(output, "{out}")?;
        }
        output.flush()?;
    }
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(input: &str) -> String {
        let mut db = Database::in_memory();
        let mut out = Vec::new();
        run_session(&mut db, input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn one_reply_per_command() {
        assert_eq!(session("SET a 1\nGET a\nGET b\n"), "OK\n1\n\n");
    }

    #[test]
    fn exit_stops_processing() {
        assert_eq!(session("SET a 1\nEXIT\nGET a\n"), "OK\n");
    }

    #[test]
    fn blank_lines_are_ignored_and_bad_quotes_reported() {
        assert_eq!(
            session("\n   \nGET \"x\n"),
            "ERR unterminated quoted string\n"
        );
    }
}
