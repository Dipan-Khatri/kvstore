//! Command-line entry point: opens `data.db` in the current directory,
//! replays it, then serves commands from STDIN until `EXIT` or end of input.

use std::io::{self, BufWriter};
use std::path::Path;
use std::process::ExitCode;

use kvstore::{run_session, Database, DATA_FILE};

fn main() -> ExitCode {
    let mut db = match Database::open(Path::new(DATA_FILE)) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("failed to open {DATA_FILE}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let stdin = io::stdin();
    let mut stdout = BufWriter::new(io::stdout().lock());
    match run_session(&mut db, stdin.lock(), &mut stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("I/O error: {e}");
            ExitCode::FAILURE
        }
    }
}
