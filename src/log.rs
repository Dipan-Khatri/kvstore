//! The append-only log (`data.db`).
//!
//! Every mutation is written as one line (see [`crate::parser::encode`]) and
//! flushed to disk with `fsync` before the command returns. A committed
//! transaction is written in a single `write` wrapped in `BEGIN` / `COMMIT`
//! marker lines, so on replay either the whole block applies or none of it.
//!
//! On open the log is scanned: complete records are returned for replay, and
//! a torn tail (a partial last line, or a `BEGIN` block with no `COMMIT`, left
//! by a crash) is truncated away so later appends start on a clean line.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::parser::{encode, tokenize};

/// Marker line opening a transaction block.
pub const TX_BEGIN: &str = "BEGIN";
/// Marker line closing a transaction block.
pub const TX_COMMIT: &str = "COMMIT";

/// A single log record: the tokens of one mutating command.
pub type Record = Vec<String>;

/// Handle to the on-disk append-only log.
#[derive(Debug)]
pub struct AppendLog {
    file: File,
}

/// Result of scanning raw log bytes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Records that should be replayed, in order.
    pub records: Vec<Record>,
    /// Byte length of the valid prefix of the log.
    pub valid_len: u64,
}

/// Parses raw log contents into replayable records.
pub fn scan(bytes: &[u8]) -> Scan {
    let mut out = Scan::default();
    let mut pending: Option<Vec<Record>> = None;
    // Offset just past the last line that left the log in a consistent state.
    let mut safe_len = 0usize;
    let mut offset = 0usize;

    // Walk the log one complete (newline-terminated) line at a time. Bytes
    // after the last newline are a torn write and are never visited.
    //
    // Outside a transaction, records go straight to the output. After a
    // `BEGIN` they are held in `pending` and only released by `COMMIT`; if
    // the log ends first, the block is dropped and `safe_len` still points
    // just before its `BEGIN`, so `open` truncates it away.
    while let Some(nl) = bytes[offset..].iter().position(|&b| b == b'\n') {
        let end = offset + nl + 1;
        let line = String::from_utf8_lossy(&bytes[offset..offset + nl]);
        offset = end;

        // A line that cannot be parsed is skipped rather than aborting
        // recovery of everything after it.
        let Ok(tokens) = tokenize(&line) else {
            if pending.is_none() {
                safe_len = end;
            }
            continue;
        };

        match tokens.as_slice() {
            [] => {}
            [m] if m == TX_BEGIN => pending = Some(Vec::new()),
            [m] if m == TX_COMMIT => {
                if let Some(block) = pending.take() {
                    out.records.extend(block);
                }
            }
            _ => match pending.as_mut() {
                Some(block) => block.push(tokens),
                None => out.records.push(tokens),
            },
        }
        if pending.is_none() {
            safe_len = end;
        }
    }

    out.valid_len = safe_len as u64;
    out
}

impl AppendLog {
    /// Opens (creating if needed) the log at `path`, repairs any torn tail and
    /// returns the handle together with the records to replay.
    pub fn open(path: &Path) -> io::Result<(Self, Vec<Record>)> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let scanned = scan(&bytes);

        if scanned.valid_len < bytes.len() as u64 {
            file.set_len(scanned.valid_len)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::End(0))?;

        Ok((Self { file }, scanned.records))
    }

    /// Appends records and forces them to stable storage.
    pub fn append(&mut self, records: &[Record]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut buf = String::new();
        for record in records {
            buf.push_str(&encode(record));
            buf.push('\n');
        }
        self.file.write_all(buf.as_bytes())?;
        self.file.sync_data()
    }

    /// Appends records as one atomic transaction block.
    pub fn append_transaction(&mut self, records: &[Record]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut block = Vec::with_capacity(records.len() + 2);
        block.push(vec![TX_BEGIN.to_string()]);
        block.extend(records.iter().cloned());
        block.push(vec![TX_COMMIT.to_string()]);
        self.append(&block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(s: &str) -> Record {
        tokenize(s).unwrap()
    }

    #[test]
    fn scans_plain_records() {
        let s = scan(b"SET a 1\nSET b 2\n");
        assert_eq!(s.records, vec![rec("SET a 1"), rec("SET b 2")]);
        assert_eq!(s.valid_len, 16);
    }

    #[test]
    fn drops_torn_last_line() {
        let s = scan(b"SET a 1\nSET b");
        assert_eq!(s.records, vec![rec("SET a 1")]);
        assert_eq!(s.valid_len, 8);
    }

    #[test]
    fn applies_committed_transactions_only() {
        let s = scan(b"SET a 1\nBEGIN\nSET b 2\nCOMMIT\nBEGIN\nSET c 3\n");
        assert_eq!(s.records, vec![rec("SET a 1"), rec("SET b 2")]);
        // The dangling BEGIN block is outside the valid prefix.
        assert_eq!(
            s.valid_len,
            "SET a 1\nBEGIN\nSET b 2\nCOMMIT\n".len() as u64
        );
    }

    #[test]
    fn skips_unparseable_lines() {
        let s = scan(b"SET a \"oops\nSET b 2\n");
        assert_eq!(s.records, vec![rec("SET b 2")]);
    }
}
