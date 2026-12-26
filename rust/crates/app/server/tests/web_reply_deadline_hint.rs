//! `charliebot web reply` on a real server with a stub backend: a reply that names a future date prints the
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
/// The backends of the server and of the CLI's checks. The pool holds one codex option, which answers every probe
/// with clean readings; the Claude options are the ones the default cron seeds name.
const BACKENDS: &str = "backends:\n  pools:\n    - {id: pool, label: Pool, rule: rotate, members: [codex-synthetic]}\n  calls:\n    new_session: claude-synthetic\n    cold_read: pool\n    probe: pool\n  options:\n    - id: codex-synthetic\n      label: Synthetic Codex\n      type: codex\n      model: synthetic-model\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n";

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
  let bin = root.path().join("bin");
  write_fake_codex(&bin);
  let _server = Server::start_with_backends(
    root.path(),
    &home,
    &root.path().join("server.log"),
    &server_bin,
    &repo_root,
    &[],
    BACKENDS,
  );

  let posted = web_reply(&cli, root.path(), &home, &bin, &repo_root, &reply, HINT_SESSION);
  assert!(
    posted.status.success(),
    "the reply failed: {}\nstdout: {}\nstderr: {}",
    posted.status,
    String::from_utf8_lossy(&posted.stdout),
    String::from_utf8_lossy(&posted.stderr),
  );
  // The hint goes to stderr, so stdout stays the readback's JSON.
  serde_json::from_slice::<serde_json::Value>(&posted.stdout).expect("stdout is JSON");
  let stderr = String::from_utf8_lossy(&posted.stderr);
  assert_eq!(stderr.matches("note:").count(), 1, "{stderr}");
  assert!(stderr.contains(FAR_DATE), "{stderr}");
  assert!(stderr.contains("scheduled task"), "{stderr}");

  let covered =
    web_reply(&cli, root.path(), &home, &bin, &repo_root, &covered_reply, COVERED_SESSION);
  assert!(
    covered.status.success(),
    "the covered reply failed: {}\nstdout: {}\nstderr: {}",
    covered.status,
    String::from_utf8_lossy(&covered.stdout),
    String::from_utf8_lossy(&covered.stderr),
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

/// A `codex` that answers every probe with clean readings for the eleven questions a reply probe asks a session with no
/// user message and no Goal — (1) to (10) and the undo question (12); (11) and (13) are not asked — so the reply posts.
/// Question (1) is read from its `CODES:` line, so its none stands there; an answer without that line is unreadable.
fn write_fake_codex(bin: &Path) {
  fs::create_dir_all(bin).expect("the fake binary directory is created");
  let answer = std::iter::once("(1) CODES: none".to_string())
    .chain((2..=10).chain([12]).map(|number| format!("({number}) none")))
    .collect::<Vec<_>>()
    .join("\n");
  let event = json!({"type": "item.completed", "item": {"type": "agent_message", "text": answer}})
    .to_string();
  let codex = bin.join("codex");
  charliebot_shell_harness::write_executable(
    &codex,
    format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{event}'\n"),
  );
}

/// `charliebot web reply` through the built CLI, with the sandbox's `bin/` as the head of `PATH` so the fake `codex`
/// answers the cold reads.
fn web_reply(
  cli: &Path,
  root: &Path,
  home: &Path,
  bin: &Path,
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
    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
    .env("HOME", root)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", repo_root)
    .output()
    .expect("the reply runs")
}
