//! The exit status that tells a supervisor which signal stopped the server.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};

fn exit_code_after(signal: &str, port: u16) -> Option<i32> {
    let directory = tempfile::tempdir().unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_floway"))
        .arg("serve")
        .env("FLOWAY_DB_PATH", directory.path().join("floway.db"))
        .env("FLOWAY_FILES_DIR", directory.path().join("files"))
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
