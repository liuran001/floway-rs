//! The exit status that tells a supervisor which signal stopped the server.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

fn exit_code_after(signal: &str, port: u16) -> Option<i32> {
    let directory = tempfile::tempdir().unwrap();
    exit_code_in(directory.path(), signal, port, "")
}

fn exit_code_in(directory: &Path, signal: &str, port: u16, journal_mode: &str) -> Option<i32> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_floway"))
        .arg("serve")
        .env("FLOWAY_DB_PATH", directory.join("floway.db"))
        .env("FLOWAY_FILES_DIR", directory.join("files"))
        .env("FLOWAY_SQLITE_JOURNAL_MODE", journal_mode)
        .env("ADMIN_KEY", "test")
        .env("HOST", "127.0.0.1")
        .env("PORT", port.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    assert!(
        lines.any(|line| line.unwrap().contains("listening on")),
        "the server says that it listens"
    );
    let sent = Command::new("kill")
        .args([format!("-{signal}"), server.id().to_string()])
        .status();
    assert!(sent.unwrap().success());
    server.wait().unwrap().code()
}

#[test]
fn signals_end_the_server_with_their_exit_codes() {
    assert_eq!(exit_code_after("INT", 18_931), Some(130));
    assert_eq!(exit_code_after("TERM", 18_932), Some(143));
}

#[test]
fn a_write_ahead_log_ends_up_in_the_file() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(exit_code_in(directory.path(), "TERM", 18_933, "wal"), Some(143));
    let log = std::fs::metadata(directory.path().join("floway.db-wal")).map_or(0, |log| log.len());
    assert_eq!(log, 0);
    // The header of the file says that others have to look for a log.
    // <https://www.sqlite.org/fileformat.html#file_format_version_numbers>
    let header = std::fs::read(directory.path().join("floway.db")).unwrap();
    assert_eq!(header[18..20], [2, 2]);
}
