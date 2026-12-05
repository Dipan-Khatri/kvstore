# kvstore — a persistent key-value store in Rust

A small Redis-like key-value store for the *Build Your Own Database* project
(CSCE 4350). Commands are read from STDIN, replies are written to STDOUT, and
every write is appended to `data.db` and `fsync`ed before the reply is printed.

## Build and run

```sh
cargo build --release
./target/release/kvstore        # Windows: .\target\release\kvstore.exe
```

`data.db` is created in the current working directory. On startup the log is
replayed to rebuild the in-memory index.

```text
SET greeting "hello world"
OK
GET greeting
hello world
GET missing

EXIT
```

## Commands

| Group | Command | Reply |
|---|---|---|
| Basic | `SET k v`, `GET k`, `EXIT` / `QUIT` | `OK`; value or empty line |
| Delete / exist | `DEL k [k…]`, `EXISTS k [k…]` | count |
| Multi | `MSET k1 v1 [k2 v2…]`, `MGET k1 [k2…]` | `OK`; one line per key |
| Expiry | `EXPIRE k secs`, `TTL k`, `PERSIST k` | `1`/`0`; seconds, `-1` no TTL, `-2` missing |
| Range | `RANGE start end` | keys in `[start, end]`, then `END`; `""` = unbounded |
| Transactions | `BEGIN`, `COMMIT`, `ABORT` (`ROLLBACK`) | `OK` |
| Hashes | `HSET h f v [f v…]`, `HGET h f`, `HGETALL h`, `HDEL h f…` | new-field count; value; field/value lines |
| Lists | `LPUSH k v…`, `RPUSH k v…`, `LPOP k`, `RPOP k`, `LRANGE k start stop`, `LLEN k` | length; element; elements |
| Counters | `INCR k`, `DECR k`, `INCRBY k n`, `DECRBY k n` | new value |
| Management | `FLUSHDB`, `DBSIZE` | `OK`; key count |

A missing value prints as an empty line. Errors start with `ERR` or
`WRONGTYPE`. Command names are case-insensitive. Arguments with spaces can be
double-quoted (`SET k "a b"`), with `\"`, `\\`, `\n`, `\t` escapes.

## Design

| Module | Responsibility |
|---|---|
| `src/index.rs` | `SortedIndex` — a hand-written ordered index: a sorted `Vec<(String, V)>` with binary search. No `HashMap`/`BTreeMap`. Inserts replace, so the last write wins. Range scans are two binary searches. Hashes reuse it for their fields. |
| `src/parser.rs` | Tokenizer for input lines and the encoder for log lines (same grammar, so records round-trip). |
| `src/log.rs` | The append-only log. Each mutation is one line; a committed transaction is one `BEGIN … COMMIT` block written in a single `write` + `fsync`. On open, a torn last line or an unfinished block left by a crash is truncated. |
| `src/db.rs` | The engine: dispatch, strings, hashes, lists, counters, TTLs, transactions. |
| `src/reply.rs` | Reply type and how it prints. |
| `src/main.rs` | Opens `data.db` and runs the STDIN/STDOUT loop. |

**Persistence.** Mutations are logged *before* the in-memory index changes.
Replay sends every record through the same code path as live commands, with
logging turned off.

**Expiry.** `EXPIRE` is logged as `PEXPIREAT key <absolute ms>`, so a restart
doesn't extend a TTL. Expired keys are removed lazily on access, and that
removal is logged as a `DEL`, so replay always sees the same state the live
process saw.

**Transactions.** `BEGIN` snapshots the index and buffers log records.
Commands inside the block apply to memory, so reads see them. `COMMIT` writes
the buffer as one atomic block. `ABORT` restores the snapshot. A block left
open at `EXIT` or after a crash is discarded.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Unit tests live next to each module. `tests/cli.rs` runs the compiled binary
end to end, including restarts and crash recovery. GitHub Actions
(`.github/workflows/ci.yml`) runs formatting, Clippy and the tests on Linux,
Windows and macOS.

## Gradebot

```sh
cargo build --release
gradebot project1 --dir . --run "./target/release/kvstore"
```

The rubric output is in `gradebot_screenshot.png`.
