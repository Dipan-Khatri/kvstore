//! Black-box tests: run the compiled binary in a scratch directory, pipe
//! commands into STDIN and check STDOUT, including across restarts.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::sleep;
use std::time::Duration;

/// A unique, auto-deleted working directory for one test.
struct Workdir(PathBuf);

impl Workdir {
    fn new(name: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kvstore-test-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Runs the binary once with `input` on STDIN and returns STDOUT lines.
    fn run(&self, input: &str) -> Vec<String> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kvstore"))
            .current_dir(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn kvstore");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn creates_data_file() {
    let wd = Workdir::new("datafile");
    wd.run("SET key1 value1\nEXIT\n");
    assert!(wd.path().join("data.db").exists());
}

#[test]
fn persists_across_restarts() {
    let wd = Workdir::new("persist");
    wd.run("SET a 1\nSET b 2\nSET a 3\nDEL b\nEXIT\n");
    assert_eq!(wd.run("GET a\nGET b\nEXISTS b\n"), ["3", "", "0"]);
}

#[test]
fn persists_without_exit() {
    // No EXIT: the process just sees end of input, like being killed mid-run.
    let wd = Workdir::new("noexit");
    wd.run("SET k v\n");
    assert_eq!(wd.run("GET k\n"), ["v"]);
}

#[test]
fn all_types_survive_restart() {
    let wd = Workdir::new("types");
    wd.run(concat!(
        "HSET h f1 v1\nHSET h f2 v2\n",
        "LPUSH l a\nRPUSH l b\nLPUSH l c\nLPOP l\n",
        "INCR n\nINCR n\nDECR n\nINCR n\n",
        "SET \"spaced key\" \"spaced value\"\n",
        "EXIT\n",
    ));
    assert_eq!(
        wd.run("HGETALL h\nLRANGE l 0 -1\nGET n\nGET \"spaced key\"\n"),
        ["f1", "v1", "f2", "v2", "a", "b", "2", "spaced value"]
    );
}

#[test]
fn transactions_only_persist_on_commit() {
    let wd = Workdir::new("tx");
    wd.run("BEGIN\nSET lost 1\nABORT\nBEGIN\nSET kept 2\nCOMMIT\nBEGIN\nSET open 3\nEXIT\n");
    assert_eq!(wd.run("GET lost\nGET kept\nGET open\n"), ["", "2", ""]);
}

#[test]
fn flushdb_persists() {
    let wd = Workdir::new("flush");
    wd.run("SET a 1\nFLUSHDB\nSET b 2\n");
    assert_eq!(wd.run("GET a\nGET b\n"), ["", "2"]);
}

#[test]
fn expiry_survives_restart() {
    let wd = Workdir::new("ttl");
    wd.run("SET short v\nEXPIRE short 1\nSET long v\nEXPIRE long 100\n");
    sleep(Duration::from_millis(1_100));
    let out = wd.run("GET short\nTTL short\nGET long\nTTL long\n");
    assert_eq!(out[..3], ["", "-2", "v"]);
    let ttl: i64 = out[3].parse().unwrap();
    assert!((90..=100).contains(&ttl), "ttl was {ttl}");
}

#[test]
fn recovers_from_torn_write() {
    let wd = Workdir::new("torn");
    wd.run("SET good 1\n");
    // Simulate a crash mid-write and an unfinished transaction block.
    let db = wd.path().join("data.db");
    let mut f = fs::OpenOptions::new().append(true).open(&db).unwrap();
    f.write_all(b"BEGIN\nSET half 2\nSET torn").unwrap();
    drop(f);

    assert_eq!(wd.run("GET good\nGET half\nSET after 3\n"), ["1", "", "OK"]);
    assert_eq!(wd.run("GET after\nGET half\n"), ["3", ""]);
}

#[test]
fn gradebot_style_range() {
    let wd = Workdir::new("range");
    let out =
        wd.run("FLUSHDB\nMSET a v1 b v2 c v3 d v4 e v5\nRANGE b d\nRANGE \"\" c\nRANGE d \"\"\n");
    assert_eq!(
        out,
        ["OK", "OK", "b", "c", "d", "END", "a", "b", "c", "END", "d", "e", "END"]
    );
}
