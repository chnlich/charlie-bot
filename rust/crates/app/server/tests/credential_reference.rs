//! An access key written as a 1Password reference, on a real server with a fake `op`: while the key cannot be read
//! the server refuses requests, and once it can the key gates them. A command gets the value from that server.
//!
//! The test is `#[ignore = "integration"]`, so the integration job runs it on the binaries it builds.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_shell_harness::{built_binary, write_executable};
use tempfile::Builder;

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use support::Server;

const REFERENCE: &str = "op://Vault/CharlieBot/access-key";
const KEY: &str = "synthetic-referenced-access-key";

/// The status code and body of one GET.
fn get(port: u16, path: &str, bearer: Option<&str>) -> (u16, String) {
  let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the server accepts");
  let authorization =
    bearer.map(|key| format!("Authorization: Bearer {key}\r\n")).unwrap_or_default();
  write!(
    stream,
    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}Connection: close\r\n\r\n"
  )
  .expect("the request is sent");
  let mut answer = String::new();
  stream.read_to_string(&mut answer).expect("the answer arrives");
  let status = answer.split_whitespace().nth(1).and_then(|code| code.parse().ok());
  (status.expect("a status line"), answer)
}

#[test]
#[ignore = "integration"]
fn a_referenced_access_key_fails_closed_and_then_gates_requests() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let cli = built_binary("charliebot");
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("credential-reference-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(home.join("sessions")).expect("the home is created");
  let fakes = root.path().join("fakes");
  fs::create_dir(&fakes).expect("the fake directory is created");
  let value = fakes.join("value");
  write_executable(&fakes.join("op"), format!("#!/bin/sh\nexec cat {}\n", value.display()));
  let credentials = home.join("credentials.yaml");
  let text = format!(
    "onepassword:\n  service_account_token: synthetic\ncharliebot:\n  access_key: {REFERENCE}\n"
  );
  fs::write(&credentials, &text).expect("the credentials are written");
  let log = root.path().join("server.log");
  let path = format!("{}:/usr/bin:/bin", fakes.display());
  let server =
    Server::start(root.path(), &home, &log, &server_bin, &repo_root, &[("PATH", path.as_str())]);

  for bearer in [None, Some(KEY), Some(REFERENCE)] {
    let (status, answer) = get(server.port(), "/api/sessions/", bearer);
    assert_eq!(status, 500, "an unreadable key admits no request: {answer}");
  }

  fs::write(&value, KEY).expect("the value is written");
  fs::write(&credentials, format!("{text}# saved again\n")).expect("the file is saved");
  let started = Instant::now();
  while get(server.port(), "/api/sessions/", Some(KEY)).0 != 200 {
    assert!(started.elapsed() < Duration::from_secs(30), "the saved file is fetched again");
    thread::sleep(Duration::from_millis(100));
  }
  assert_eq!(get(server.port(), "/api/sessions/", None).0, 401);

  let read = Command::new(&cli)
    .args(["release-helper", "credential-key"])
    .arg(&credentials)
    .arg("charliebot.access_key")
    .env_clear()
    .env("CHARLIEBOT_HOME", &home)
    .env("HOME", root.path())
    .output()
    .expect("the command runs");
  assert_eq!(String::from_utf8_lossy(&read.stdout), format!("{KEY}\n"));
  let logged = fs::read_to_string(&log).expect("the server log reads");
  assert!(!logged.contains(KEY), "the fetched value is in no log line");
}
