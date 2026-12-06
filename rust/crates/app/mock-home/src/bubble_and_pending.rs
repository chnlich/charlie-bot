//! The version 18 fixture of the serve home: one artifact-comment bubble in one serve session's chat, and one open sudo
//! request, which the home card's badge counts.
//!
//! The bubble is the message that a comment tray posts: a `[Artifact comments · <path>] (<n>)` header, then one
//! numbered entry per comment (`buildClickMessage` in `web/static/js/comment_post.js`). It is a user message of the
//! session's log, placed ahead of the session's last user line (its checkpoint), so the newest message the page shows
//! does not change. Its path is a long synthetic artifact path, and its entries are prose that this crate writes.
//!
//! The badge counts the open requests in `<home>/host_auth_requests/` (`sudo_api::home_pending_count`). The request is
//! one `pending` record in the server's form (`SudoRecord`). Its expiry is set past the live window: a request expires
//! `SUDO_REQUEST_TTL_SEC` after its creation, and the poller then wakes its session (`sudo_api::expire_due`). A request
//! written at the seed's own time would expire before any trial reads it. The directory is dot-prefixed, the seed's
//! name for a profile directory that the trial copies by rule, as it copies `.cron.d`: a dot-prefixed directory of the
//! seed root is not a session, so the trial's session copy skips it. `scripts/release/trial.sh` has no rule for this
//! directory yet, so a trial that script builds shows no badge.
//!
//! Only the session at `BUBBLE_INDEX` of a serve home gets the fixture. Every other session, and every other version,
//! is written as before.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use charliebot_core::event_types::USER;
use charliebot_core::text_repr::sha256_hex;
use charliebot_store::{encode_line, layout};
use serde_json::{Value, json};

use crate::artifact_cards;
use crate::{DataVersion, Shape};

/// The plan index of the session that holds the fixture, in the serve shape's plan order (index 9 of seed 1's home at
/// 14451 sessions). The session is an active manager session with no task and no web status, and it is not a
/// cron-bound session. No round note, ux driver, staging file, repository file, bench scenario file or perf report
/// names its id.
pub(crate) const BUBBLE_INDEX: usize = 9;
/// The directory of the request file at the home's root, in the profile directory's name with a leading dot.
pub(crate) const REQUESTS_DIR: &str = ".host_auth_requests";
/// The id of the open request: `sr_` and twelve lowercase hex digits, the form `sudo_request::is_valid_id` accepts.
const REQUEST_ID: &str = "sr_6c1e2a9f0b37";
/// The expiry of the open request: past the live window, so the request stays open for every trial.
const REQUEST_EXPIRES_AT: &str = "2099-01-01T00:00:00Z";
/// The synthetic artifact file name of the bubble: a debug page's name, 55 characters.
const BUBBLE_ARTIFACT: &str = "debug_queue-render-timing-rollout-batch-sidebar_v1.html";
/// The host alias and the command of the open request. The alias is synthetic and the command only reads a log.
const REQUEST_HOST: &str = "mock-host";
const REQUEST_COMMAND: &str = "journalctl --since '1 hour ago' --no-pager -u mock-review-queue";

/// Checks that a home of `data_version`, `shape` and `sessions` can hold the fixture. A version 18 home is a serve home
/// that reaches `BUBBLE_INDEX`; any other request for it is refused before anything is written.
pub(crate) fn check_home(data_version: DataVersion, shape: Shape, sessions: usize) -> Result<()> {
  if !data_version.seeds_bubble_and_pending() {
    return Ok(());
  }
  if shape != Shape::ServeTaskTree {
    bail!("version {} writes its fixture into the serve-task-tree shape only, not {shape:?}", data_version.as_str());
  }
  if sessions <= BUBBLE_INDEX {
    bail!("version {} needs more than {BUBBLE_INDEX} sessions for its fixture, not {sessions}", data_version.as_str());
  }
  Ok(())
}

/// Writes the fixture of the session at plan index `index`, whose id is `id`, whose directory in the staged home is
/// `session_dir` and whose home root is `staging`. Returns the bytes that the bubble adds to the session's log, which
/// are zero when `data_version` writes no fixture or `index` is another session.
pub(crate) fn write_node(
  data_version: DataVersion,
  index: usize,
  id: &str,
  staging: &Path,
  session_dir: &Path,
) -> Result<u64> {
  if !data_version.seeds_bubble_and_pending() || index != BUBBLE_INDEX {
    return Ok(0);
  }
  let log = layout::chat_events_path(session_dir);
  let text = fs::read(&log).with_context(|| format!("cannot read {}", log.display()))?;
  let (offset, stamp) = checkpoint_line(&text, &log)?;
  let row = encode_line(&json!({"type": USER, "content": bubble_text(id), "timestamp": stamp}));
  let added = artifact_cards::splice(&log, &text, offset, row.as_bytes())?;
  write_open_request(staging, id, &stamp)?;
  Ok(added)
}

/// The byte offset of the session's last user line (its checkpoint) and that line's timestamp. The bubble takes that
/// offset and timestamp, so it lands ahead of the checkpoint and the checkpoint stays the newest user message.
fn checkpoint_line(text: &[u8], log: &Path) -> Result<(usize, String)> {
  let mut offset = 0;
  let mut found = None;
  for line in text.split_inclusive(|byte| *byte == b'\n') {
    let event: Value =
      serde_json::from_slice(line).with_context(|| format!("{} holds a line that is not JSON", log.display()))?;
    if event["type"] == USER {
      let stamp = event["timestamp"]
        .as_str()
        .with_context(|| format!("{} holds a user line without a timestamp", log.display()))?;
      found = Some((offset, stamp.to_string()));
    }
    offset += line.len();
  }
  found.with_context(|| format!("{} holds no user line for the artifact-comment bubble to precede", log.display()))
}

/// Writes the open request beside the staged sessions, in `REQUESTS_DIR`.
fn write_open_request(staging: &Path, session_id: &str, stamp: &str) -> Result<()> {
  let dir = staging.join(REQUESTS_DIR);
  fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
  let path = dir.join(format!("{REQUEST_ID}.json"));
  let body = serde_json::to_vec_pretty(&request_record(session_id, stamp))?;
  fs::write(&path, body).with_context(|| format!("cannot write {}", path.display()))
}

/// The bubble's message for the session `session_id`: the header with the artifact path, then three numbered entries,
/// each with its answer lines. With a 36-character session id the path is 112 characters, which wraps in a phone's
/// bubble. The message runs to 13 lines, past the ten that a folded user message shows, so the page folds it behind
/// its control.
pub(crate) fn bubble_text(session_id: &str) -> String {
  let path = format!("/sessions/{session_id}/artifacts/{BUBBLE_ARTIFACT}");
  let lines = [
    format!("[Artifact comments \u{b7} {path}] (3)"),
    String::new(),
    "1. \u{25b8} Rollout section \u{203a} \"drain the queue in batches of sixteen\"".to_string(),
    "   \u{21b3} Keep the batch size in one constant so the batch test reads it.".to_string(),
    "   The sidebar render budget is one frame, so sixteen rows fit.".to_string(),
    "   Name the constant after the budget it keeps.".to_string(),
    String::new(),
    "2. \u{25b8} Retry policy \u{203a} \"a timeout doubles the wait each time\"".to_string(),
    "   \u{21b3} Cap the doubling at thirty seconds.".to_string(),
    String::new(),
    "3. \u{25b8} Summary \u{203a} \"the summary lists every failed batch\"".to_string(),
    "   \u{21b3} Add the batch index to each failed row.".to_string(),
    "   Readers scan by index, not by time.".to_string(),
  ];
  lines.join("\n")
}

/// The open request of the fixture for the session `session_id`, created at `stamp`: the server's `SudoRecord` in its
/// JSON form, with `pending` status and no decision. It names no password and no real host.
pub(crate) fn request_record(session_id: &str, stamp: &str) -> Value {
  json!({
    "id": REQUEST_ID,
    "session_id": session_id,
    "host": REQUEST_HOST,
    "command": REQUEST_COMMAND,
    "sha256": sha256_hex(&format!("{REQUEST_HOST}\n{REQUEST_COMMAND}")),
    "reason": "Read the review queue log for the batch that failed.",
    "rollback": "Read only: the command changes nothing.",
    "change_ticket": null,
    "timeout_sec": 300,
    "status": "pending",
    "created_at": stamp,
    "expires_at": REQUEST_EXPIRES_AT,
    "decided_at": null,
    "finished_at": null,
    "exit_code": null,
    "output_summary": null
  })
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::event_types::MASTER_DONE;
  use charliebot_store::{encode_line, layout};
  use serde_json::json;

  use super::*;

  const STAMP: &str = "2026-11-19T00:00:05Z";

  /// A log of three turns, each a question, an answer and a turn separator, as `artifact_cards`' tests write one.
  fn turn_log(path: &Path) -> String {
    let mut lines = String::new();
    for turn in 0..3 {
      lines.push_str(&encode_line(&json!({"type": USER, "content": format!("question {turn}"), "timestamp": STAMP})));
      lines.push_str(&encode_line(&json!({"type": "assistant", "message": {"content": []}, "timestamp": STAMP})));
      lines.push_str(&encode_line(&json!({"type": MASTER_DONE, "timestamp": format!("2026-11-19T00:00:{turn:02}Z")})));
    }
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, &lines).unwrap();
    lines
  }

  #[test]
  fn the_bubble_lands_ahead_of_the_checkpoint_and_the_request_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("home");
    let session_dir = staging.join("session-bubble");
    let log = layout::chat_events_path(&session_dir);
    let original = turn_log(&log);

    let added = write_node(DataVersion::V18, BUBBLE_INDEX, "session-bubble", &staging, &session_dir).unwrap();

    let grown = fs::read_to_string(&log).unwrap();
    assert_eq!(grown.len() as u64, original.len() as u64 + added);
    let rows: Vec<&str> = grown.lines().collect();
    let events: Vec<Value> = rows.iter().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect();
    let original_lines: Vec<&str> = original.lines().collect();
    let bubble = rows.iter().position(|line| line.contains("[Artifact comments")).expect("the bubble is written");
    let checkpoint = events.iter().rposition(|event| event["type"] == USER).unwrap();
    assert!(bubble < checkpoint, "the bubble sits ahead of the checkpoint");
    assert_eq!(events[checkpoint]["content"], "question 2", "the checkpoint is the last question");
    assert_eq!(events[bubble]["type"], USER);
    assert_eq!(events[bubble]["content"], bubble_text("session-bubble"));
    let kept: Vec<&str> = rows.iter().copied().filter(|line| original_lines.contains(line)).collect();
    assert_eq!(kept, original_lines, "every other line keeps its bytes");

    let request_path = staging.join(REQUESTS_DIR).join(format!("{REQUEST_ID}.json"));
    let request: Value = serde_json::from_slice(&fs::read(&request_path).unwrap()).unwrap();
    assert_eq!(request["status"], "pending");
    assert_eq!(request["session_id"], "session-bubble");
    assert_eq!(request["expires_at"], REQUEST_EXPIRES_AT);
  }

  #[test]
  fn other_sessions_and_other_versions_get_no_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("home");
    let session_dir = staging.join("session-other");
    let log = layout::chat_events_path(&session_dir);
    let original = turn_log(&log);

    assert_eq!(write_node(DataVersion::V18, BUBBLE_INDEX + 1, "session-other", &staging, &session_dir).unwrap(), 0);
    assert_eq!(write_node(DataVersion::V17, BUBBLE_INDEX, "session-other", &staging, &session_dir).unwrap(), 0);
    assert_eq!(fs::read_to_string(&log).unwrap(), original);
    assert!(!staging.join(REQUESTS_DIR).exists());
  }

  #[test]
  fn the_fixture_refuses_a_home_that_cannot_hold_it() {
    assert!(check_home(DataVersion::V17, Shape::Default, 1).is_ok());
    assert!(check_home(DataVersion::V18, Shape::ServeTaskTree, BUBBLE_INDEX + 1).is_ok());
    assert!(check_home(DataVersion::V18, Shape::Default, BUBBLE_INDEX + 1).is_err());
    assert!(check_home(DataVersion::V18, Shape::ServeTaskTree, BUBBLE_INDEX).is_err());
  }
}
