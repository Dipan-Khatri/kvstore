//! The database engine: command dispatch, data types, expiry and transactions.
//!
//! # Durability model
//!
//! Every mutating command is appended to the log *before* the in-memory index
//! changes, and the append is `fsync`ed. On startup the log is replayed through
//! the same [`Database::execute_at`] path with logging and expiry checks
//! switched off, so replay applies exactly the same state transitions.
//!
//! # Expiry
//!
//! `EXPIRE` is logged as `PEXPIREAT key <absolute-ms>` so replay does not
//! depend on when the program restarts. Keys are expired lazily: whenever a
//! command touches an expired key it is removed *and a `DEL` is logged*. That
//! keeps replay deterministic — e.g. an `INCR` that ran after a key expired
//! replays against the same (deleted) state, not the old value.
//!
//! # Transactions
//!
//! `BEGIN` snapshots the index and starts buffering log records. Commands in
//! the block apply to memory immediately (so reads see them). `COMMIT` writes
//! the buffer to disk as one atomic block; `ABORT` restores the snapshot and
//! drops the buffer.

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::index::SortedIndex;
use crate::log::{AppendLog, Record};
use crate::reply::Reply;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const NOT_INTEGER: &str = "value is not an integer or out of range";

/// Every command name the engine understands (used for arity errors).
const COMMANDS: &[&str] = &[
    "SET",
    "GET",
    "DEL",
    "EXISTS",
    "MSET",
    "MGET",
    "EXPIRE",
    "PEXPIREAT",
    "TTL",
    "PERSIST",
    "RANGE",
    "BEGIN",
    "COMMIT",
    "ABORT",
    "ROLLBACK",
    "HSET",
    "HGET",
    "HGETALL",
    "HDEL",
    "LPUSH",
    "RPUSH",
    "LPOP",
    "RPOP",
    "LRANGE",
    "LLEN",
    "INCR",
    "DECR",
    "INCRBY",
    "DECRBY",
    "FLUSHDB",
    "DBSIZE",
];

/// The value stored under a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A plain string (also used for counters).
    Str(String),
    /// A hash of field → value, using the same ordered index as the keyspace.
    Hash(SortedIndex<String>),
    /// A list supporting pushes and pops at both ends.
    List(VecDeque<String>),
}

/// A stored value plus its optional expiry time (Unix epoch milliseconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The stored value.
    pub value: Value,
    /// When the key expires, if ever.
    pub expires_at: Option<u64>,
}

impl Entry {
    fn new(value: Value) -> Self {
        Self {
            value,
            expires_at: None,
        }
    }
}

/// State kept while a `BEGIN` block is open.
#[derive(Debug)]
struct Transaction {
    snapshot: SortedIndex<Entry>,
    pending: Vec<Record>,
}

/// The key-value store.
#[derive(Debug)]
pub struct Database {
    data: SortedIndex<Entry>,
    log: Option<AppendLog>,
    tx: Option<Transaction>,
    /// True while replaying the log at startup: no logging, no lazy expiry.
    replaying: bool,
}

/// Current wall-clock time in Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Builds a log record from a command name and its arguments.
fn record_of(name: &str, args: &[String]) -> Record {
    std::iter::once(name.to_string())
        .chain(args.iter().cloned())
        .collect()
}

/// Translates a Redis-style list index (negative counts from the end).
///
/// Returns the inclusive `(start, stop)` slice to read, or `None` when the
/// requested window is empty. Examples for a 3-element list: `0 -1` → `(0, 2)`,
/// `-100 100` → `(0, 2)` (both ends clamped), `2 1` → `None`.
fn list_bounds(len: usize, start: i64, stop: i64) -> Option<(usize, usize)> {
    let len = i64::try_from(len).ok()?;
    // Negative indices count back from the end (-1 is the last element).
    // A start that is still negative after that is clamped to the head;
    // a stop past the end is clamped to the tail.
    let start = if start < 0 {
        (start + len).max(0)
    } else {
        start
    };
    let stop = if stop < 0 {
        stop + len
    } else {
        stop.min(len - 1)
    };
    if len == 0 || start > stop || start >= len || stop < 0 {
        return None;
    }
    Some((usize::try_from(start).ok()?, usize::try_from(stop).ok()?))
}

impl Database {
    /// Creates a database with no backing file (used by tests).
    pub fn in_memory() -> Self {
        Self {
            data: SortedIndex::new(),
            log: None,
            tx: None,
            replaying: false,
        }
    }

    /// Opens the log at `path`, replaying it to rebuild the in-memory index.
    pub fn open(path: &Path) -> io::Result<Self> {
        let (log, records) = AppendLog::open(path)?;
        let mut db = Self::in_memory();
        db.replaying = true;
        for record in &records {
            // Records were valid when written; a bad one is skipped, not fatal.
            let _ = db.execute_at(record, 0);
        }
        db.replaying = false;
        db.log = Some(log);
        Ok(db)
    }

    /// Whether a `BEGIN` block is currently open.
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }

    /// Number of keys currently stored (including not-yet-purged expired ones).
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the store holds no keys.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Executes one command using the current wall-clock time.
    pub fn execute(&mut self, tokens: &[String]) -> io::Result<Reply> {
        self.execute_at(tokens, now_ms())
    }

    /// Executes one command as if the time were `now` (epoch milliseconds).
    ///
    /// Returns `Err` only for I/O failures writing the log; user mistakes
    /// come back as [`Reply::Error`].
    pub fn execute_at(&mut self, tokens: &[String], now: u64) -> io::Result<Reply> {
        let Some((name, args)) = tokens.split_first() else {
            return Ok(Reply::err("empty command"));
        };
        let cmd = name.to_ascii_uppercase();
        let n = args.len();

        // Dispatch on (command, argument count). Arity rules live in the match
        // guards; a known command with the wrong count falls through to the
        // "wrong number of arguments" arm near the bottom.
        match (cmd.as_str(), n) {
            ("SET", 2) => self.set(args),
            ("GET", 1) => self.get(&args[0], now),
            ("DEL", 1..) => self.del(args, now),
            ("EXISTS", 1..) => self.exists(args, now),
            ("MSET", 2..) if n % 2 == 0 => self.mset(args),
            ("MGET", 1..) => self.mget(args, now),
            ("EXPIRE", 2) => self.expire(args, now),
            ("PEXPIREAT", 2) => self.pexpireat(args, now),
            ("TTL", 1) => self.ttl(&args[0], now),
            ("PERSIST", 1) => self.persist(args, now),
            ("RANGE", 2) => self.range(&args[0], &args[1], now),
            ("BEGIN", 0) => Ok(self.begin()),
            ("COMMIT", 0) => self.commit(),
            ("ABORT" | "ROLLBACK", 0) => Ok(self.abort()),
            ("HSET", 3..) if n % 2 == 1 => self.hset(args, now),
            ("HGET", 2) => self.hget(&args[0], &args[1], now),
            ("HGETALL", 1) => self.hgetall(&args[0], now),
            ("HDEL", 2..) => self.hdel(args, now),
            ("LPUSH", 2..) => self.push(&cmd, args, true, now),
            ("RPUSH", 2..) => self.push(&cmd, args, false, now),
            ("LPOP", 1) => self.pop(&cmd, args, true, now),
            ("RPOP", 1) => self.pop(&cmd, args, false, now),
            ("LRANGE", 3) => self.lrange(args, now),
            ("LLEN", 1) => self.llen(&args[0], now),
            ("INCR", 1) => self.incr_by(&cmd, args, 1, now),
            ("DECR", 1) => self.incr_by(&cmd, args, -1, now),
            ("INCRBY" | "DECRBY", 2) => match args[1].parse::<i64>() {
                Ok(d) if cmd == "INCRBY" => self.incr_by(&cmd, args, d, now),
                Ok(d) => match d.checked_neg() {
                    Some(neg) => self.incr_by(&cmd, args, neg, now),
                    None => Ok(Reply::err(NOT_INTEGER)),
                },
                Err(_) => Ok(Reply::err(NOT_INTEGER)),
            },
            ("FLUSHDB", 0) => self.flushdb(),
            ("DBSIZE", 0) => Ok(Reply::Int(
                i64::try_from(self.data.len()).unwrap_or(i64::MAX),
            )),
            (c, _) if COMMANDS.contains(&c) => Ok(Reply::err(format!(
                "wrong number of arguments for '{}' command",
                c.to_ascii_lowercase()
            ))),
            (c, _) => Ok(Reply::err(format!("unknown command '{c}'"))),
        }
    }

    // ----------------------------------------------------------------- helpers

    /// Persists a record: buffered inside a transaction, appended otherwise.
    fn record(&mut self, record: Record) -> io::Result<()> {
        if self.replaying {
            return Ok(());
        }
        if let Some(tx) = self.tx.as_mut() {
            tx.pending.push(record);
            return Ok(());
        }
        match self.log.as_mut() {
            Some(log) => log.append(&[record]),
            None => Ok(()),
        }
    }

    /// Removes `key` (and logs the removal) if its TTL has passed.
    fn purge_expired(&mut self, key: &str, now: u64) -> io::Result<()> {
        if self.replaying {
            return Ok(());
        }
        let expired = self
            .data
            .get(key)
            .and_then(|e| e.expires_at)
            .is_some_and(|at| at <= now);
        if expired {
            self.record(vec!["DEL".to_string(), key.to_string()])?;
            self.data.remove(key);
        }
        Ok(())
    }

    /// Purges every expired key (used before scanning the whole keyspace).
    fn purge_all_expired(&mut self, now: u64) -> io::Result<()> {
        if self.replaying {
            return Ok(());
        }
        let expired: Vec<String> = self
            .data
            .iter()
            .filter(|(_, e)| e.expires_at.is_some_and(|at| at <= now))
            .map(|(k, _)| k.to_string())
            .collect();
        for key in expired {
            self.purge_expired(&key, now)?;
        }
        Ok(())
    }

    // --------------------------------------------------------- string commands

    fn set(&mut self, args: &[String]) -> io::Result<Reply> {
        self.record(record_of("SET", args))?;
        self.data
            .insert(args[0].clone(), Entry::new(Value::Str(args[1].clone())));
        Ok(Reply::Ok)
    }

    fn get(&mut self, key: &str, now: u64) -> io::Result<Reply> {
        self.purge_expired(key, now)?;
        Ok(match self.data.get(key).map(|e| &e.value) {
            None => Reply::Nil,
            Some(Value::Str(s)) => Reply::Bulk(s.clone()),
            Some(_) => Reply::Error(WRONGTYPE.into()),
        })
    }

    fn del(&mut self, keys: &[String], now: u64) -> io::Result<Reply> {
        // Collect the distinct keys that really exist first, so the log record
        // only names keys that were deleted and `DEL a a` counts `a` once.
        let mut present: Vec<String> = Vec::new();
        for key in keys {
            self.purge_expired(key, now)?;
            if self.data.contains_key(key) && !present.contains(key) {
                present.push(key.clone());
            }
        }
        if !present.is_empty() {
            self.record(record_of("DEL", &present))?;
            for key in &present {
                self.data.remove(key);
            }
        }
        Ok(Reply::Int(i64::try_from(present.len()).unwrap_or(i64::MAX)))
    }

    fn exists(&mut self, keys: &[String], now: u64) -> io::Result<Reply> {
        let mut count = 0;
        for key in keys {
            self.purge_expired(key, now)?;
            if self.data.contains_key(key) {
                count += 1;
            }
        }
        Ok(Reply::Int(count))
    }

    fn mset(&mut self, args: &[String]) -> io::Result<Reply> {
        self.record(record_of("MSET", args))?;
        for [key, value] in args.as_chunks::<2>().0 {
            self.data
                .insert(key.clone(), Entry::new(Value::Str(value.clone())));
        }
        Ok(Reply::Ok)
    }

    fn mget(&mut self, keys: &[String], now: u64) -> io::Result<Reply> {
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            self.purge_expired(key, now)?;
            out.push(match self.data.get(key).map(|e| &e.value) {
                Some(Value::Str(s)) => Reply::Bulk(s.clone()),
                _ => Reply::Nil,
            });
        }
        Ok(Reply::Array(out))
    }

    fn incr_by(&mut self, name: &str, args: &[String], delta: i64, now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        // A missing key counts as 0. Validate and compute before logging so a
        // failed INCR (non-integer, overflow) never reaches the log.
        let current = match self.data.get(key).map(|e| &e.value) {
            None => 0,
            Some(Value::Str(s)) => match s.parse::<i64>() {
                Ok(v) => v,
                Err(_) => return Ok(Reply::err(NOT_INTEGER)),
            },
            Some(_) => return Ok(Reply::Error(WRONGTYPE.into())),
        };
        let Some(next) = current.checked_add(delta) else {
            return Ok(Reply::err("increment or decrement would overflow"));
        };
        self.record(record_of(name, args))?;
        match self.data.get_mut(key) {
            // Keep any TTL, as Redis does.
            Some(entry) => entry.value = Value::Str(next.to_string()),
            None => {
                self.data
                    .insert(key.clone(), Entry::new(Value::Str(next.to_string())));
            }
        }
        Ok(Reply::Int(next))
    }

    // ---------------------------------------------------------------- expiry

    fn expire(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let Ok(seconds) = args[1].parse::<i64>() else {
            return Ok(Reply::err(NOT_INTEGER));
        };
        let key = &args[0];
        self.purge_expired(key, now)?;
        if !self.data.contains_key(key) {
            return Ok(Reply::Int(0));
        }
        if seconds <= 0 {
            self.record(vec!["DEL".to_string(), key.clone()])?;
            self.data.remove(key);
            return Ok(Reply::Int(1));
        }
        let at = now.saturating_add(u64::try_from(seconds).unwrap_or(0).saturating_mul(1000));
        self.pexpireat(&[key.clone(), at.to_string()], now)
    }

    fn pexpireat(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let Ok(at) = args[1].parse::<u64>() else {
            return Ok(Reply::err(NOT_INTEGER));
        };
        let key = &args[0];
        self.purge_expired(key, now)?;
        if !self.data.contains_key(key) {
            return Ok(Reply::Int(0));
        }
        self.record(record_of("PEXPIREAT", args))?;
        if let Some(entry) = self.data.get_mut(key) {
            entry.expires_at = Some(at);
        }
        // An absolute time already in the past expires the key right away.
        self.purge_expired(key, now)?;
        Ok(Reply::Int(1))
    }

    fn persist(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        let has_ttl = self.data.get(key).is_some_and(|e| e.expires_at.is_some());
        if !has_ttl {
            return Ok(Reply::Int(0));
        }
        self.record(record_of("PERSIST", args))?;
        if let Some(entry) = self.data.get_mut(key) {
            entry.expires_at = None;
        }
        Ok(Reply::Int(1))
    }

    fn ttl(&mut self, key: &str, now: u64) -> io::Result<Reply> {
        self.purge_expired(key, now)?;
        Ok(Reply::Int(match self.data.get(key) {
            None => -2,
            Some(Entry {
                expires_at: None, ..
            }) => -1,
            // Round up so a freshly set `EXPIRE k 10` reports 10, not 9.
            Some(Entry {
                expires_at: Some(at),
                ..
            }) => i64::try_from(at.saturating_sub(now).div_ceil(1000)).unwrap_or(i64::MAX),
        }))
    }

    // ----------------------------------------------------------------- range

    fn range(&mut self, start: &str, end: &str, now: u64) -> io::Result<Reply> {
        self.purge_all_expired(now)?;
        let start = (!start.is_empty()).then_some(start);
        let end = (!end.is_empty()).then_some(end);
        let mut out: Vec<Reply> = self
            .data
            .range(start, end)
            .map(|(k, _)| Reply::Bulk(k.to_string()))
            .collect();
        out.push(Reply::Bulk("END".to_string()));
        Ok(Reply::Array(out))
    }

    // ---------------------------------------------------------- transactions

    fn begin(&mut self) -> Reply {
        if self.tx.is_some() {
            return Reply::err("transaction already in progress");
        }
        self.tx = Some(Transaction {
            snapshot: self.data.clone(),
            pending: Vec::new(),
        });
        Reply::Ok
    }

    fn commit(&mut self) -> io::Result<Reply> {
        let Some(tx) = self.tx.take() else {
            return Ok(Reply::err("no transaction in progress"));
        };
        if let Some(log) = self.log.as_mut() {
            log.append_transaction(&tx.pending)?;
        }
        Ok(Reply::Ok)
    }

    fn abort(&mut self) -> Reply {
        match self.tx.take() {
            Some(tx) => {
                self.data = tx.snapshot;
                Reply::Ok
            }
            None => Reply::err("no transaction in progress"),
        }
    }

    // ---------------------------------------------------------------- hashes

    fn hset(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        if matches!(self.data.get(key), Some(e) if !matches!(e.value, Value::Hash(_))) {
            return Ok(Reply::Error(WRONGTYPE.into()));
        }
        self.record(record_of("HSET", args))?;
        if !self.data.contains_key(key) {
            self.data
                .insert(key.clone(), Entry::new(Value::Hash(SortedIndex::new())));
        }
        let mut added = 0;
        if let Some(Entry {
            value: Value::Hash(hash),
            ..
        }) = self.data.get_mut(key)
        {
            for [field, value] in args[1..].as_chunks::<2>().0 {
                if hash.insert(field.clone(), value.clone()).is_none() {
                    added += 1;
                }
            }
        }
        Ok(Reply::Int(added))
    }

    fn hget(&mut self, key: &str, field: &str, now: u64) -> io::Result<Reply> {
        self.purge_expired(key, now)?;
        Ok(match self.data.get(key).map(|e| &e.value) {
            None => Reply::Nil,
            Some(Value::Hash(h)) => h.get(field).map_or(Reply::Nil, |v| Reply::Bulk(v.clone())),
            Some(_) => Reply::Error(WRONGTYPE.into()),
        })
    }

    fn hgetall(&mut self, key: &str, now: u64) -> io::Result<Reply> {
        self.purge_expired(key, now)?;
        Ok(match self.data.get(key).map(|e| &e.value) {
            None => Reply::Array(Vec::new()),
            Some(Value::Hash(h)) => Reply::Array(
                h.iter()
                    .flat_map(|(f, v)| [Reply::Bulk(f.to_string()), Reply::Bulk(v.clone())])
                    .collect(),
            ),
            Some(_) => Reply::Error(WRONGTYPE.into()),
        })
    }

    fn hdel(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        let present = match self.data.get(key).map(|e| &e.value) {
            None => return Ok(Reply::Int(0)),
            Some(Value::Hash(h)) => {
                let mut fields: Vec<&String> = Vec::new();
                for f in &args[1..] {
                    if h.contains_key(f) && !fields.contains(&f) {
                        fields.push(f);
                    }
                }
                fields.len()
            }
            Some(_) => return Ok(Reply::Error(WRONGTYPE.into())),
        };
        if present == 0 {
            return Ok(Reply::Int(0));
        }
        self.record(record_of("HDEL", args))?;
        let mut now_empty = false;
        if let Some(Entry {
            value: Value::Hash(h),
            ..
        }) = self.data.get_mut(key)
        {
            for f in &args[1..] {
                h.remove(f);
            }
            now_empty = h.is_empty();
        }
        if now_empty {
            self.data.remove(key);
        }
        Ok(Reply::Int(i64::try_from(present).unwrap_or(i64::MAX)))
    }

    // ----------------------------------------------------------------- lists

    fn push(&mut self, name: &str, args: &[String], front: bool, now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        if matches!(self.data.get(key), Some(e) if !matches!(e.value, Value::List(_))) {
            return Ok(Reply::Error(WRONGTYPE.into()));
        }
        self.record(record_of(name, args))?;
        if !self.data.contains_key(key) {
            self.data
                .insert(key.clone(), Entry::new(Value::List(VecDeque::new())));
        }
        let mut len = 0;
        if let Some(Entry {
            value: Value::List(list),
            ..
        }) = self.data.get_mut(key)
        {
            for v in &args[1..] {
                if front {
                    list.push_front(v.clone());
                } else {
                    list.push_back(v.clone());
                }
            }
            len = list.len();
        }
        Ok(Reply::Int(i64::try_from(len).unwrap_or(i64::MAX)))
    }

    fn pop(&mut self, name: &str, args: &[String], front: bool, now: u64) -> io::Result<Reply> {
        let key = &args[0];
        self.purge_expired(key, now)?;
        match self.data.get(key).map(|e| &e.value) {
            None => return Ok(Reply::Nil),
            Some(Value::List(_)) => {}
            Some(_) => return Ok(Reply::Error(WRONGTYPE.into())),
        }
        self.record(record_of(name, args))?;
        let mut popped = None;
        let mut now_empty = false;
        if let Some(Entry {
            value: Value::List(list),
            ..
        }) = self.data.get_mut(key)
        {
            popped = if front {
                list.pop_front()
            } else {
                list.pop_back()
            };
            now_empty = list.is_empty();
        }
        if now_empty {
            self.data.remove(key);
        }
        Ok(popped.map_or(Reply::Nil, Reply::Bulk))
    }

    fn lrange(&mut self, args: &[String], now: u64) -> io::Result<Reply> {
        let (Ok(start), Ok(stop)) = (args[1].parse::<i64>(), args[2].parse::<i64>()) else {
            return Ok(Reply::err(NOT_INTEGER));
        };
        let key = &args[0];
        self.purge_expired(key, now)?;
        Ok(match self.data.get(key).map(|e| &e.value) {
            None => Reply::Array(Vec::new()),
            Some(Value::List(list)) => match list_bounds(list.len(), start, stop) {
                None => Reply::Array(Vec::new()),
                Some((lo, hi)) => Reply::Array(
                    list.range(lo..=hi)
                        .map(|v| Reply::Bulk(v.clone()))
                        .collect(),
                ),
            },
            Some(_) => Reply::Error(WRONGTYPE.into()),
        })
    }

    fn llen(&mut self, key: &str, now: u64) -> io::Result<Reply> {
        self.purge_expired(key, now)?;
        Ok(match self.data.get(key).map(|e| &e.value) {
            None => Reply::Int(0),
            Some(Value::List(l)) => Reply::Int(i64::try_from(l.len()).unwrap_or(i64::MAX)),
            Some(_) => Reply::Error(WRONGTYPE.into()),
        })
    }

    // ------------------------------------------------------------ management

    fn flushdb(&mut self) -> io::Result<Reply> {
        self.record(vec!["FLUSHDB".to_string()])?;
        self.data.clear();
        Ok(Reply::Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::tokenize;

    fn run(db: &mut Database, line: &str) -> Vec<String> {
        run_at(db, line, 1_000_000)
    }

    fn run_at(db: &mut Database, line: &str, now: u64) -> Vec<String> {
        db.execute_at(&tokenize(line).unwrap(), now)
            .unwrap()
            .render()
    }

    #[test]
    fn set_get_overwrite_and_missing() {
        let mut db = Database::in_memory();
        assert_eq!(run(&mut db, "SET k v1"), ["OK"]);
        assert_eq!(run(&mut db, "GET k"), ["v1"]);
        run(&mut db, "SET k v2");
        assert_eq!(run(&mut db, "GET k"), ["v2"]);
        assert_eq!(run(&mut db, "GET missing"), [""]);
        assert_eq!(run(&mut db, "set lower case"), ["OK"]);
        assert_eq!(run(&mut db, "get lower"), ["case"]);
    }

    #[test]
    fn del_and_exists() {
        let mut db = Database::in_memory();
        run(&mut db, "SET a 1");
        assert_eq!(run(&mut db, "EXISTS a"), ["1"]);
        assert_eq!(run(&mut db, "DEL a a nope"), ["1"]);
        assert_eq!(run(&mut db, "EXISTS a"), ["0"]);
        assert_eq!(run(&mut db, "DEL a"), ["0"]);
        assert_eq!(run(&mut db, "GET a"), [""]);
    }

    #[test]
    fn mset_mget() {
        let mut db = Database::in_memory();
        assert_eq!(run(&mut db, "MSET a 1 b 2"), ["OK"]);
        assert_eq!(run(&mut db, "MGET b a z"), ["2", "1", ""]);
        assert!(run(&mut db, "MSET a")[0].starts_with("ERR wrong number"));
    }

    #[test]
    fn expire_and_ttl() {
        let mut db = Database::in_memory();
        run_at(&mut db, "SET k v", 0);
        assert_eq!(run_at(&mut db, "TTL k", 0), ["-1"]);
        assert_eq!(run_at(&mut db, "EXPIRE k 10", 0), ["1"]);
        assert_eq!(run_at(&mut db, "TTL k", 0), ["10"]);
        assert_eq!(run_at(&mut db, "TTL k", 9_500), ["1"]);
        assert_eq!(run_at(&mut db, "GET k", 9_999), ["v"]);
        assert_eq!(run_at(&mut db, "GET k", 10_000), [""]);
        assert_eq!(run_at(&mut db, "TTL k", 10_000), ["-2"]);
        assert_eq!(run_at(&mut db, "EXPIRE nope 5", 0), ["0"]);
    }

    #[test]
    fn persist_clears_ttl() {
        let mut db = Database::in_memory();
        run_at(&mut db, "SET k v", 0);
        run_at(&mut db, "EXPIRE k 5", 0);
        assert_eq!(run_at(&mut db, "PERSIST k", 0), ["1"]);
        assert_eq!(run_at(&mut db, "TTL k", 100_000), ["-1"]);
    }

    #[test]
    fn range_queries() {
        let mut db = Database::in_memory();
        run(&mut db, "MSET a v1 b v2 c v3 d v4 e v5");
        assert_eq!(run(&mut db, "RANGE b d"), ["b", "c", "d", "END"]);
        assert_eq!(run(&mut db, r#"RANGE "" c"#), ["a", "b", "c", "END"]);
        assert_eq!(run(&mut db, r#"RANGE d """#), ["d", "e", "END"]);
        assert_eq!(run(&mut db, "RANGE x z"), ["END"]);
    }

    #[test]
    fn transactions_commit_and_abort() {
        let mut db = Database::in_memory();
        run(&mut db, "SET keep 1");
        assert_eq!(run(&mut db, "BEGIN"), ["OK"]);
        run(&mut db, "SET k v");
        run(&mut db, "DEL keep");
        assert_eq!(run(&mut db, "GET k"), ["v"]);
        assert_eq!(run(&mut db, "ABORT"), ["OK"]);
        assert_eq!(run(&mut db, "GET k"), [""]);
        assert_eq!(run(&mut db, "GET keep"), ["1"]);

        run(&mut db, "BEGIN");
        assert!(run(&mut db, "BEGIN")[0].starts_with("ERR"));
        run(&mut db, "SET k v");
        assert_eq!(run(&mut db, "COMMIT"), ["OK"]);
        assert_eq!(run(&mut db, "GET k"), ["v"]);
        assert!(run(&mut db, "COMMIT")[0].starts_with("ERR"));
        assert!(run(&mut db, "ABORT")[0].starts_with("ERR"));
    }

    #[test]
    fn hashes() {
        let mut db = Database::in_memory();
        assert_eq!(run(&mut db, "HSET h f1 v1"), ["1"]);
        assert_eq!(run(&mut db, "HSET h f2 v2 f1 v1b"), ["1"]);
        assert_eq!(run(&mut db, "HGET h f1"), ["v1b"]);
        assert_eq!(run(&mut db, "HGET h nope"), [""]);
        assert_eq!(run(&mut db, "HGETALL h"), ["f1", "v1b", "f2", "v2"]);
        assert_eq!(run(&mut db, "HDEL h f1 f2"), ["2"]);
        assert_eq!(run(&mut db, "EXISTS h"), ["0"]);
    }

    #[test]
    fn lists() {
        let mut db = Database::in_memory();
        assert_eq!(run(&mut db, "LPUSH l item1"), ["1"]);
        assert_eq!(run(&mut db, "RPUSH l item2"), ["2"]);
        assert_eq!(run(&mut db, "LPUSH l item3"), ["3"]);
        assert_eq!(run(&mut db, "LRANGE l 0 -1"), ["item3", "item1", "item2"]);
        assert_eq!(run(&mut db, "LRANGE l 1 1"), ["item1"]);
        assert_eq!(run(&mut db, "LRANGE l -2 100"), ["item1", "item2"]);
        assert_eq!(run(&mut db, "LRANGE l 5 10"), ["(empty)"]);
        assert_eq!(run(&mut db, "LLEN l"), ["3"]);
        assert_eq!(run(&mut db, "LPOP l"), ["item3"]);
        assert_eq!(run(&mut db, "RPOP l"), ["item2"]);
        assert_eq!(run(&mut db, "RPOP l"), ["item1"]);
        assert_eq!(run(&mut db, "LPOP l"), [""]);
    }

    #[test]
    fn counters() {
        let mut db = Database::in_memory();
        assert_eq!(run(&mut db, "INCR c"), ["1"]);
        assert_eq!(run(&mut db, "INCR c"), ["2"]);
        assert_eq!(run(&mut db, "DECR c"), ["1"]);
        assert_eq!(run(&mut db, "INCRBY c 10"), ["11"]);
        assert_eq!(run(&mut db, "DECRBY c 5"), ["6"]);
        run(&mut db, "SET s abc");
        assert!(run(&mut db, "INCR s")[0].starts_with("ERR"));
        run(&mut db, &format!("SET big {}", i64::MAX));
        assert!(run(&mut db, "INCR big")[0].contains("overflow"));
    }

    #[test]
    fn wrong_types_are_rejected() {
        let mut db = Database::in_memory();
        run(&mut db, "SET s v");
        run(&mut db, "LPUSH l x");
        assert!(run(&mut db, "LPUSH s x")[0].starts_with("WRONGTYPE"));
        assert!(run(&mut db, "HSET l f v")[0].starts_with("WRONGTYPE"));
        assert!(run(&mut db, "GET l")[0].starts_with("WRONGTYPE"));
    }

    #[test]
    fn flushdb_and_errors() {
        let mut db = Database::in_memory();
        run(&mut db, "MSET a 1 b 2");
        assert_eq!(run(&mut db, "DBSIZE"), ["2"]);
        assert_eq!(run(&mut db, "FLUSHDB"), ["OK"]);
        assert_eq!(run(&mut db, "GET a"), [""]);
        assert!(db.is_empty());
        assert!(run(&mut db, "BOGUS")[0].starts_with("ERR unknown command"));
        assert!(run(&mut db, "GET")[0].starts_with("ERR wrong number"));
    }

    #[test]
    fn list_bounds_math() {
        assert_eq!(list_bounds(3, 0, -1), Some((0, 2)));
        assert_eq!(list_bounds(3, -100, 100), Some((0, 2)));
        assert_eq!(list_bounds(3, 2, 1), None);
        assert_eq!(list_bounds(0, 0, -1), None);
        assert_eq!(list_bounds(3, 0, -4), None);
    }
}
