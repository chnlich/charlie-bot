//! The server's `/token-usage` page reads the seeded ledger of the current data version. The page computes its weeks
//! from the server's clock, and the seeded calls are dated in November 2026, so the check moves them by whole weeks into
//! the Pacific week before the one the clock is in. In that week the seeded calls hold a model with no list price, so
//! the page refuses the request: it fails rather than sum that model to zero.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use charliebot_mock_home::usage_ledger::{weeks_to_last_pacific_week, write_shifted_to};
use charliebot_mock_home::{DATA_VERSION, DEFAULT_SEED, Language, Shape, generate::generate};
use support::Server;

const SESSIONS: usize = 3;
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// A GET of `path` on the server, as HTTP/1.0 so the answer carries no chunked framing. Returns the status and body.
fn get(server: &Server, path: &str) -> (u16, String) {
  let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts a connection");
  stream.set_read_timeout(Some(READ_TIMEOUT)).expect("the read timeout is set");
  write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("the response has a head");
  let status = head.split_whitespace().nth(1).expect("the status line has a code");
  (status.parse().expect("the status code is a number"), body.to_owned())
}

// The check starts a server and waits for its readiness, so it runs in the integration tier with the minified check.
#[test]
#[ignore = "integration"]
fn the_token_usage_page_refuses_a_last_week_with_a_model_that_has_no_list_price() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("token-usage-ledger-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  generate(&home.join("sessions"), SESSIONS, DEFAULT_SEED, Shape::Default, Language::English, DATA_VERSION)
    .expect("the current mock home is generated");

  // The server reads its ledger at `usage/ledger.sqlite3`. The generated home's ledger is at its root; this check
  // writes the same calls, moved into the last Pacific week, where the server reads them.
  let usage = home.join("usage");
  fs::create_dir_all(&usage).expect("the usage directory is created");
  write_shifted_to(
    &usage.join("ledger.sqlite3"),
    weeks_to_last_pacific_week().expect("the last Pacific week"),
    DATA_VERSION,
  )
  .expect("the ledger is written");

  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &server_bin, &repo_root, &[]);
  let (status, _body) = get(&server, "/token-usage");
  assert_eq!(status, 500, "the page refuses a last week that holds a model with no list price");
}
