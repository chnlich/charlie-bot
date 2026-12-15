//! `GET /` on a fresh profile home renders the page with HTTP 200, and a usage ledger that cannot be read hides the
//! usage strip without failing the page.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use serde_json::json;

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use support::Server;

const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// One Claude login, Codex and OpenCode: the three providers the usage panel reads on a fresh home.
const FRESH_BACKENDS: &str = "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: codex-luna\n      label: Codex Luna\n      type: codex\n      model: gpt-6-luna\n    - id: opencode-x\n      label: OpenCode\n      type: opencode\n      model: org/model\n  calls:\n    new_session: claude-synthetic\n";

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

fn write_session(home: &Path, id: &str) {
  let dir = home.join("sessions").join(id);
  fs::create_dir_all(dir.join("data")).expect("the session directory is created");
  fs::write(dir.join(METADATA_FILE_NAME), json!({"id": id, "name": id, "profile": "worker"}).to_string())
    .expect("the session metadata is written");
  fs::write(dir.join("data/chat_events.jsonl"), "").expect("the session event log is created");
}

/// A server over a new home, with one session when `with_session` holds and the usage ledger `ledger` when given.
/// The returned directory holds the server log and stays alive with the server.
fn start(with_session: bool, ledger: Option<&str>) -> (tempfile::TempDir, PathBuf, Server) {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("fresh-home-index-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the fresh home is created");
  if with_session {
    write_session(&home, "sess-fresh");
  }
  if let Some(text) = ledger {
    fs::create_dir_all(home.join("state")).expect("the state directory is created");
    fs::write(home.join("state/quota_ledger.json"), text).expect("the usage ledger is written");
  }
  let log = root.path().join("server.log");
  let server = Server::start_with_backends(root.path(), &home, &log, &server_bin, &repo_root, &[], FRESH_BACKENDS);
  (root, log, server)
}

/// The server log's lines that mention `needle`.
fn log_lines(log: &Path, needle: &str) -> Vec<String> {
  fs::read_to_string(log).unwrap_or_default().lines().filter(|line| line.contains(needle)).map(str::to_owned).collect()
}

#[test]
#[ignore = "integration"]
fn a_fresh_profile_home_renders_the_index_page_with_200() {
  for with_session in [false, true] {
    let (_root, log, server) = start(with_session, None);
    for gap in [Duration::ZERO, Duration::from_secs(3)] {
      thread::sleep(gap);
      let (status, body) = get(&server, "/");
      assert_eq!(status, 200, "with_session={with_session}: GET / body: {:?}", body.get(..body.len().min(300)));
      if with_session {
        assert!(body.contains("id=\"ext-usage-initial\""), "a session's page shows the usage strip");
      }
    }
    assert!(log_lines(&log, "status=500").is_empty(), "no request failed: {:?}", log_lines(&log, "status=500"));
    assert!(log_lines(&log, "ext_usage_initial_failed").is_empty(), "the strip read succeeds on a fresh home");
    assert!(log_lines(&log, "Exception in ASGI application").is_empty(), "no page raised an exception");
    drop(server);
  }
}

#[test]
#[ignore = "integration"]
fn an_unreadable_usage_ledger_hides_the_strip_and_the_page_still_renders() {
  for with_session in [false, true] {
    let (_root, log, server) = start(with_session, Some("{"));
    let (status, body) = get(&server, "/");
    assert_eq!(status, 200, "with_session={with_session}: GET / body: {:?}", body.get(..body.len().min(300)));
    assert!(!body.contains("id=\"ext-usage-initial\""), "a failed read omits the inline payload");
    // The welcome page, which a home without a session shows, carries no strip element to hide.
    if with_session {
      assert!(body.contains("id='ext-usage-strip' class='hidden "), "a failed read hides the strip");
    }

    let failed = log_lines(&log, "ext_usage_initial_failed");
    assert!(!failed.is_empty(), "the failed read is logged");
    assert!(
      failed.iter().any(|line| line.contains("quota_ledger.json") && line.contains("EOF while parsing")),
      "the log names the real error, not a bare variant: {failed:?}"
    );
    assert!(log_lines(&log, "status=500").is_empty(), "the page does not fail");
    drop(server);
  }
}
