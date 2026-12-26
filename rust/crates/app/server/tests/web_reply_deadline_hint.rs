//! `charliebot web reply` on a real server: a reply that names a future date prints the
//! post-reply deadline hint once and still exits 0, and a session whose pending trigger already covers the date prints
//! nothing more than the post itself.
//!
//! The test is `#[ignore = "integration"]`, so the integration job runs it on the binaries it builds.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_shell_harness::built_binary;
use serde_json::json;

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use support::Server;

const ACCESS_KEY: &str = "reply-deadline-hint-key";
const HINT_SESSION: &str = "sess-deadline-hint";
const COVERED_SESSION: &str = "sess-deadline-covered";
/// A date every run finds in the future, so the hint names a scheduled task.
const FAR_DATE: &str = "2099-01-09";

#[test]
#[ignore = "integration"]
fn a_reply_naming_a_future_date_prints_the_deadline_hint_once() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let cli = built_binary("charliebot");
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("reply-deadline-hint-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  write_session(&home, HINT_SESSION);
  write_session(&home, COVERED_SESSION);
  write_pending_trigger(&home, COVERED_SESSION);
  let reply = write_reply(&home, HINT_SESSION, &format!("I will check back on {FAR_DATE}."));
  let covered_reply =
    write_reply(&home, COVERED_SESSION, &format!("I will check back on {FAR_DATE}."));
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let server_log = root.path().join("server.log");
  let _server = Server::start(root.path(), &home, &server_log, &server_bin, &repo_root, &[]);

  let posted = web_reply(&cli, root.path(), &home, &repo_root, &reply, HINT_SESSION);
  assert!(
    posted.status.success(),
    "the reply failed: {}\nstdout: {}\nstderr: {}\nserver log:\n{}",
    posted.status,
    String::from_utf8_lossy(&posted.stdout),
    String::from_utf8_lossy(&posted.stderr),
    fs::read_to_string(&server_log).unwrap_or_default(),
  );
  // The hint goes to stderr, so stdout stays the readback's JSON.
  serde_json::from_slice::<serde_json::Value>(&posted.stdout).expect("stdout is JSON");
  let stderr = String::from_utf8_lossy(&posted.stderr);
  assert_eq!(stderr.matches("note:").count(), 1, "{stderr}");
  assert!(stderr.contains(FAR_DATE), "{stderr}");
  assert!(stderr.contains("scheduled task"), "{stderr}");

  let covered = web_reply(&cli, root.path(), &home, &repo_root, &covered_reply, COVERED_SESSION);
  assert!(
    covered.status.success(),
    "the covered reply failed: {}\nstdout: {}\nstderr: {}\nserver log:\n{}",
    covered.status,
    String::from_utf8_lossy(&covered.stdout),
    String::from_utf8_lossy(&covered.stderr),
    fs::read_to_string(&server_log).unwrap_or_default(),
  );
  let stderr = String::from_utf8_lossy(&covered.stderr);
  assert!(!stderr.contains("note:"), "{stderr}");
}

/// A manager session with an empty event log, as `write_session` of the page round test writes one.
fn write_session(home: &Path, id: &str) {
  let dir = home.join("sessions").join(id);
  fs::create_dir_all(dir.join("data")).expect("the session directory is created");
  fs::write(
    dir.join(METADATA_FILE_NAME),
    json!({"id": id, "name": id, "profile": "manager"}).to_string(),
  )
  .expect("the session metadata is written");
  fs::write(dir.join("data/chat_events.jsonl"), "").expect("the session event log is created");
}

/// A pending trigger record of the session, as `trigger_files::write_trigger` serializes one.
fn write_pending_trigger(home: &Path, session_id: &str) {
  let dir = home.join("sessions").join(session_id).join("triggers");
  fs::create_dir_all(&dir).expect("the trigger directory is created");
  fs::write(
    dir.join("11111111-2222-3333-4444-555555555555.json"),
    json!({
      "id": "11111111-2222-3333-4444-555555555555",
      "session_id": session_id,
      "fire_at": "2099-01-10T00:00:00Z",
      "message": "deadline check",
      "created_at": "2026-01-01T00:00:00Z",
      "status": "pending",
    })
    .to_string(),
  )
  .expect("the trigger record is written");
}

/// The reply file inside the session's own directory, as the `--file` containment check requires.
fn write_reply(home: &Path, session_id: &str, text: &str) -> PathBuf {
  let path = home.join("sessions").join(session_id).join("reply.md");
  fs::write(&path, text).expect("the reply file is written");
  path
}

/// `charliebot web reply` through the built CLI, with a cleared environment and only the system `PATH`.
fn web_reply(
  cli: &Path,
  root: &Path,
  home: &Path,
  repo_root: &Path,
  file: &Path,
  session: &str,
) -> Output {
  Command::new(cli)
    .args(["web", "reply", "--file"])
    .arg(file)
    .args(["--session", session])
    .current_dir(root)
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", root)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", repo_root)
    .output()
    .expect("the reply runs")
}
