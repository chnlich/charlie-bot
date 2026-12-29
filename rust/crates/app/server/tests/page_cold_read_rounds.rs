//! The page cold read's two rounds, end to end on the built server and the built CLI. A worker's page gets its foreground
//! `charliebot artifact check`, which writes the page's cold-read record through the running server into the worker's
//! session. The next share of the page, a manager's reply that links it, reads that record for its round count: one read
//! that lists a code holds the share, and the second read decides it. A fake `codex` answers the probe.
//!
//! The test is `#[ignore = "integration"]`, so the integration job runs it on the binaries it builds.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_shell_harness::built_binary;
use charliebot_tasks::cold_read::PAGE;
use serde_json::{Value, json};
use tempfile::Builder;

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use support::Server;

const ACCESS_KEY: &str = "page-cold-read-rounds-key";
const WORKER: &str = "sess-rounds-worker";
const MANAGER: &str = "sess-rounds-manager";
const PAGE_NAME: &str = "sitrep_rounds.html";
/// The code that the fake reader lists on its CODES line, so each read of the page lists one.
const CODE: &str = "T636";
const REPLY: &str = "/api/internal/web/reply";
/// The backends of the server and of the CLI's checks. The pool holds one codex option, which answers through the
/// fake `codex` binary; the Claude options are the ones the default cron seeds name. The page check resolves
/// `calls.cold_read`, the status checks `calls.probe`.
const BACKENDS: &str = "backends:\n  pools:\n    - {id: pool, label: Pool, members: [codex-synthetic]}\n  calls:\n    new_session: claude-synthetic\n    cold_read: pool\n    probe: pool\n  options:\n    - id: codex-synthetic\n      label: Synthetic Codex\n      type: codex\n      billing: payg\n      model: synthetic-model\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      billing: payg\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n";

#[test]
#[ignore = "integration"]
fn a_foreground_page_read_is_the_round_the_next_share_counts() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let cli = built_binary("charliebot");
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("page-cold-read-rounds-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  write_session(&home, WORKER, "worker");
  write_session(&home, MANAGER, "manager");
  let page = home.join("sessions").join(WORKER).join("artifacts").join(PAGE_NAME);
  fs::create_dir_all(page.parent().expect("the page has a directory"))
    .expect("the artifacts directory is created");
  fs::copy(repo_root.join("prompts/sitrep_template.html"), &page).expect("the page is written");
  let page = fs::canonicalize(&page).expect("the page resolves");
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let bin = root.path().join("bin");
  write_fake_codex(&bin);
  let server = Server::start_with_backends(
    root.path(),
    &home,
    &root.path().join("server.log"),
    &server_bin,
    &repo_root,
    &[],
    BACKENDS,
  );

  // The first foreground read is recorded in the worker's session, and that one read holds the share.
  let check = run_check(&cli, root.path(), &home, &bin, &repo_root, &page);
  assert_check_passed(&check);
  let reads = page_reads(&home);
  assert_eq!(reads.len(), 1, "{reads:?}");
  assert_eq!(reads[0]["findings"], json!([CODE]), "{reads:?}");
  assert_eq!(reads[0]["page"], json!(page.display().to_string()), "{reads:?}");
  let (status, body) = share(server.port(), &page);
  assert_eq!(status, 422, "{body}");
  let detail = body["detail"].as_str().unwrap_or_default();
  assert!(detail.contains("run the page's cold read again"), "{body}");

  // The second foreground read decides the share, whatever it lists, so the page gate no longer holds the reply.
  let check = run_check(&cli, root.path(), &home, &bin, &repo_root, &page);
  assert_check_passed(&check);
  assert_eq!(page_reads(&home).len(), 2, "each foreground check records one read");
  let (status, body) = share(server.port(), &page);
  assert!(
    !body.to_string().contains("may not be delivered yet"),
    "the page still holds the share: {status} {body}"
  );
}

fn write_session(home: &Path, id: &str, profile: &str) {
  let dir = home.join("sessions").join(id);
  fs::create_dir_all(dir.join("data")).expect("the session directory is created");
  fs::write(
    dir.join(METADATA_FILE_NAME),
    json!({"id": id, "name": id, "profile": profile}).to_string(),
  )
  .expect("the session metadata is written");
  fs::write(dir.join("data/chat_events.jsonl"), "").expect("the session event log is created");
}

/// A `codex` that answers every probe with eight readable answers, the CODES line listing `CODE`.
fn write_fake_codex(bin: &Path) {
  fs::create_dir_all(bin).expect("the fake binary directory is created");
  let answer = [
    "(1) It is a status report.",
    "(2) confirmed.",
    "(3) none",
    "(4) none",
    "(5) none",
    "(6) none",
    &format!("(7) CODES: {CODE}"),
    "(8) none",
  ]
  .join("\n");
  let event = json!({"type": "item.completed", "item": {"type": "agent_message", "text": answer}})
    .to_string();
  let codex = bin.join("codex");
  charliebot_shell_harness::write_executable(
    &codex,
    format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{event}'\n"),
  );
}

/// The foreground check of `page` in the worker's session, through the built CLI.
fn run_check(
  cli: &Path,
  root: &Path,
  home: &Path,
  bin: &Path,
  repo_root: &Path,
  page: &Path,
) -> Output {
  Command::new(cli)
    .args(["artifact", "check"])
    .arg(page)
    .args(["--genre", "sitrep", "--trigger", "where are we?"])
    .current_dir(root)
    .env_clear()
    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
    .env("HOME", root)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", repo_root)
    .env(SESSION_ID_ENV, WORKER)
    .output()
    .expect("the check runs")
}

fn assert_check_passed(check: &Output) {
  assert!(
    check.status.success(),
    "the foreground check failed: {}\nstdout: {}\nstderr: {}",
    check.status,
    String::from_utf8_lossy(&check.stdout),
    String::from_utf8_lossy(&check.stderr),
  );
}

/// The page cold-read records of the worker's session that name `page`.
fn page_reads(home: &Path) -> Vec<Value> {
  let log = home.join("sessions").join(WORKER).join("data/chat_events.jsonl");
  fs::read_to_string(log)
    .expect("the worker's event log reads")
    .lines()
    .map(|line| serde_json::from_str::<Value>(line).expect("each event line is JSON"))
    .filter(|event| event["type"] == COLD_READ_CHECK && event["name"] == PAGE)
    .collect()
}

/// The share of `page`: the manager's reply that links it. The reply route runs the page gate before it reads or records
/// the reply.
fn share(port: u16, page: &Path) -> (u16, Value) {
  let text = format!(
    "The plan is at [the plan](http://127.0.0.1:{port}/absolute_filepath{})",
    page.display()
  );
  post_json(port, REPLY, &json!({"session_id": MANAGER, "text": text}))
}

fn post_json(port: u16, path: &str, body: &Value) -> (u16, Value) {
  let payload = body.to_string();
  let mut stream =
    TcpStream::connect(("127.0.0.1", port)).expect("the server accepts a connection");
  stream.set_read_timeout(Some(Duration::from_secs(30))).expect("the read timeout is set");
  write!(
    stream,
    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {ACCESS_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
    payload.len()
  )
  .expect("the request is written");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, text) = response.split_once("\r\n\r\n").expect("the response has a head");
  let status = head
    .split_whitespace()
    .nth(1)
    .and_then(|code| code.parse().ok())
    .expect("the status line names a code");
  (
    status,
    serde_json::from_str(text)
      .unwrap_or_else(|error| panic!("the body is not JSON ({error}): {text}")),
  )
}
