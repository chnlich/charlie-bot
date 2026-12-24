//! The version 18 fixture of the serve home: one synthetic serve session whose chat holds one artifact-comment bubble,
//! and one open sudo request for that session, which the home card's badge counts.
//!
//! The session's id is a UUID v5 derived from the version that added the fixture (`FIXTURE_SINCE`), a fixed namespace
//! and a fixed role (`fixture_session_id`). Every later version keeps that id, so a version 19 home holds the same
//! session as a version 18 home. Two builds of the same commit give identical trees, with no id replacement needed.
//!
//! The bubble is the message that a comment tray posts: a `[Artifact comments · <path>] (<n>)` header, then one
//! numbered entry per comment (`buildClickMessage` in `web/static/js/comment_post.js`). It is the session's only chat
//! line, a user message, and its path is a long synthetic artifact path that names the session.
//!
//! The badge counts the open requests in the home's request directory (`sudo_api::home_pending_count`). The directory
//! name is the server's `charliebot_host_auth::DIR_NAME` with a leading dot, because the seed root copies every non-dot
//! directory as a session. The trial script's rule for the dotted directory is to map it to the trial home's
//! `$TRIAL_CB_HOME/<DIR_NAME>` (`copy_seed_sessions` in `scripts/release/trial.sh`). The request is one `pending`
//! record in the server's form (`SudoRecord`). It carries no expiry: a pending request waits for the operator's
//! decision however long that takes, so the fixture stays `pending` for as long as the home is kept.
//!
//! The session is written after the planned sessions and listed last in the manifest. The manifest's `session_count`
//! counts it, as it counts every session directory; `Manifest::planned_count` takes it back out, so `reset` and
//! `append_growth` replan the same sessions. Only a version 18 or later serve home gets the fixture; every other
//! version and shape is written as before. A version 19 home also writes the artifact page that the bubble names, into
//! the session's `artifacts/` directory (`write_artifact_page`), so the bubble's link opens a page.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use charliebot_core::event_types::USER;
use charliebot_core::text_repr::sha256_hex;
use charliebot_host_auth::DIR_NAME;
use charliebot_store::metadata::{
  ARCHIVE_OFFSET, HAS_UNREAD, SCHEMA_VERSION_FIELD, TASK_PARENT_ID_FIELD,
};
use charliebot_store::{encode_line, layout};
use chrono::{NaiveDateTime, TimeDelta};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifact_cards::ARTIFACTS_DIR;
use crate::artifact_pages;
use crate::session::{self, SESSION_START_SPREAD_SECONDS, first_session_time};
use crate::{DataVersion, Language, Shape};

/// The namespace of the fixture session's id: a fixed UUID, the same in every build.
const FIXTURE_NAMESPACE: Uuid = Uuid::from_u128(0x14fac4e3_c31f_441e_beb6_76b81d573d99);
/// The role of the fixture session, which its id derives from together with `FIXTURE_SINCE`.
const FIXTURE_ROLE: &str = "bubble-and-pending-session";
/// The version that added the fixture. Its id derives from this version in every later version too, so a later home
/// holds the session of this one under the same id.
const FIXTURE_SINCE: DataVersion = DataVersion::V18;
/// The id of the open request: `sr_` and twelve lowercase hex digits, the form `sudo_request::is_valid_id` accepts.
const REQUEST_ID: &str = "sr_6c1e2a9f0b37";
/// The synthetic artifact file name of the bubble: a debug page's name, 55 characters.
const BUBBLE_ARTIFACT: &str = "debug_queue-render-timing-rollout-batch-sidebar_v1.html";
/// The name, backend and profile of the fixture session. The backend is the one the trial config names for a manager.
const SESSION_NAME: &str = "render timing review / #1";
const SESSION_BACKEND: &str = "mock-backend";
/// The host alias and the command of the open request. The alias is synthetic and the command only reads a log.
const REQUEST_HOST: &str = "mock-host";
const REQUEST_COMMAND: &str = "journalctl --since '1 hour ago' --no-pager -u mock-review-queue";

/// Checks that a home of `data_version` and `shape` can hold the fixture. A version 18 home is a serve home; any other
/// request for it is refused before anything is written.
pub(crate) fn check_home(data_version: DataVersion, shape: Shape) -> Result<()> {
  if data_version.seeds_bubble_and_pending() && shape != Shape::ServeTaskTree {
    bail!(
      "version {} writes its fixture into the serve-task-tree shape only, not {shape:?}",
      data_version.as_str()
    );
  }
  Ok(())
}

/// The fixture session that `write_session` wrote: its id and the bytes of its chat log.
pub(crate) struct FixtureSession {
  pub id: String,
  pub event_log_bytes: u64,
}

/// The fixture session's id: a UUID v5 of `FIXTURE_SINCE` and `FIXTURE_ROLE`, in `FIXTURE_NAMESPACE`.
fn fixture_session_id() -> Uuid {
  let name = format!("{}/{FIXTURE_ROLE}", FIXTURE_SINCE.as_str());
  Uuid::new_v5(&FIXTURE_NAMESPACE, name.as_bytes())
}

/// The path of the artifact page that the fixture session `session_id` holds, relative to the home root. The bubble
/// names the same file, so its link opens the page.
pub(crate) fn artifact_path(session_id: &str) -> String {
  format!("{session_id}/{ARTIFACTS_DIR}/{BUBBLE_ARTIFACT}")
}

/// Writes the artifact page that the bubble names into the fixture session's `artifacts/` directory: a debug page of
/// the artifact-page template under the bubble's file name. The page's prose is seeded by the session id and the file
/// name, so two builds write the same bytes.
fn write_artifact_page(session_dir: &Path, session_id: &str) -> Result<()> {
  let dir = session_dir.join(ARTIFACTS_DIR);
  fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
  let path = dir.join(BUBBLE_ARTIFACT);
  let html = artifact_pages::page("debug", BUBBLE_ARTIFACT, session_id, Language::Mixed)?;
  fs::write(&path, html).with_context(|| format!("cannot write {}", path.display()))
}

/// The fixture session's moment: the time its metadata records and its file times carry. The boot marker's time lies
/// one day after it.
pub(crate) fn fixture_moment() -> NaiveDateTime {
  first_session_time() + TimeDelta::seconds(SESSION_START_SPREAD_SECONDS as i64)
}

/// Writes the fixture session and its open request into the staged home, and returns the session. Returns `None` when
/// `data_version` writes no fixture. The id is printed so the build output names it. A version 19 home also writes the
/// artifact page that the bubble names.
pub(crate) fn write_session(
  data_version: DataVersion,
  staging: &Path,
) -> Result<Option<FixtureSession>> {
  if !data_version.seeds_bubble_and_pending() {
    return Ok(None);
  }
  let id = fixture_session_id().to_string();
  println!("version {} fixture session {id}", data_version.as_str());
  let moment = fixture_moment();
  let stamp = session::stamp(moment);
  let session_dir = staging.join(&id);
  fs::create_dir_all(layout::data_dir(&session_dir))
    .with_context(|| format!("cannot create {}", session_dir.display()))?;
  let timestamp = session::event_stamp(moment, 0);
  let row =
    encode_line(&json!({"type": USER, "content": bubble_text(&id), "timestamp": timestamp}));
  let log = layout::chat_events_path(&session_dir);
  fs::write(&log, row.as_bytes()).with_context(|| format!("cannot write {}", log.display()))?;
  session::write_json(
    &layout::metadata_path(&session_dir),
    &metadata(&id, SESSION_NAME, &stamp),
    b"  ",
  )?;
  session::set_session_times(&session_dir, moment)?;
  if data_version.seeds_fixture_artifact_page() {
    write_artifact_page(&session_dir, &id)?;
  }
  write_open_request(staging, &id, &stamp)?;
  Ok(Some(FixtureSession { id, event_log_bytes: row.len() as u64 }))
}

/// The metadata record of a serve fixture session, created and last updated at `stamp`: a manager session with no task,
/// in the keys every generated session's metadata holds.
pub(crate) fn metadata(session_id: &str, name: &str, stamp: &str) -> Value {
  json!({
    "id": session_id,
    "name": name,
    "status": "active",
    "profile": "manager",
    "backend": SESSION_BACKEND,
    "created_at": stamp,
    "updated_at": stamp,
    (SCHEMA_VERSION_FIELD): 2,
    (HAS_UNREAD): false,
    "starred": false,
    (TASK_PARENT_ID_FIELD): null,
    "task": null,
    (ARCHIVE_OFFSET): 0
  })
}

/// The name of the request directory in the seed root: the server's `DIR_NAME` with a leading dot.
fn request_dir_name() -> String {
  format!(".{DIR_NAME}")
}

/// Writes the open request beside the staged sessions, in the request directory.
fn write_open_request(staging: &Path, session_id: &str, stamp: &str) -> Result<()> {
  let dir = staging.join(request_dir_name());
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
    "decided_at": null,
    "finished_at": null,
    "exit_code": null,
    "output_summary": null
  })
}

#[cfg(test)]
mod tests {
  use uuid::Version;

  use super::*;

  /// The fixture writes one new session: a UUID v5 id derived from the data version, one chat line that is the bubble,
  /// a manager metadata record with no task, and one open request that names the session. A second build of the same
  /// data version writes the same id.
  #[test]
  #[ignore = "integration"]
  fn the_fixture_is_a_derived_v5_session_with_the_bubble_and_an_open_request() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("home");
    fs::create_dir_all(&staging).unwrap();

    let fixture =
      write_session(DataVersion::V18, &staging).unwrap().expect("version 18 writes the fixture");

    let id = Uuid::parse_str(&fixture.id).unwrap();
    assert_eq!(id.get_version(), Some(Version::Sha1));
    let again_dir = dir.path().join("again");
    let again =
      write_session(DataVersion::V18, &again_dir).unwrap().expect("version 18 writes the fixture");
    assert_eq!(
      again.id, fixture.id,
      "two builds of the same data version give the same fixture id"
    );
    let session_dir = staging.join(&fixture.id);
    let log = fs::read_to_string(layout::chat_events_path(&session_dir)).unwrap();
    assert_eq!(log.len() as u64, fixture.event_log_bytes);
    let rows: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 1, "the bubble is the session's only chat line");
    assert_eq!(rows[0]["type"], USER);
    assert_eq!(rows[0]["content"], bubble_text(&fixture.id));
    let metadata: Value =
      serde_json::from_slice(&fs::read(layout::metadata_path(&session_dir)).unwrap()).unwrap();
    assert_eq!(metadata["id"], fixture.id.as_str());
    assert_eq!(metadata["profile"], "manager");
    assert_eq!(metadata["task"], Value::Null);
    let request_path = staging.join(request_dir_name()).join(format!("{REQUEST_ID}.json"));
    let request: Value = serde_json::from_slice(&fs::read(&request_path).unwrap()).unwrap();
    assert_eq!(request["status"], "pending");
    assert_eq!(request["session_id"], fixture.id.as_str());
    assert!(request.get("expires_at").is_none(), "the fixture's request carries no expiry");
  }

  /// The fixture's log and metadata carry the fixture's moment as their modified time, as the other serve sessions'
  /// files do. The boot walk compares a file's modified time with the marker's time, so a wall-clock time would make
  /// the fixture read as changed after the marker.
  #[test]
  #[ignore = "integration"]
  fn the_fixture_files_carry_the_fixture_moment_as_their_modified_time() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("home");
    fs::create_dir_all(&staging).unwrap();

    let fixture =
      write_session(DataVersion::V18, &staging).unwrap().expect("version 18 writes the fixture");

    let session_dir = staging.join(&fixture.id);
    for path in [layout::chat_events_path(&session_dir), layout::metadata_path(&session_dir)] {
      let modified = fs::metadata(&path).unwrap().modified().unwrap();
      assert_eq!(modified, session::system_time(fixture_moment()), "{}", path.display());
    }
  }

  /// Other versions write no session and no request, and a version 18 home must be a serve home.
  #[test]
  #[ignore = "integration"]
  fn other_versions_write_no_fixture_and_other_shapes_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("home");
    fs::create_dir_all(&staging).unwrap();

    assert!(write_session(DataVersion::V17, &staging).unwrap().is_none());
    assert!(!staging.join(request_dir_name()).exists());
    assert!(check_home(DataVersion::V17, Shape::Default).is_ok());
    assert!(check_home(DataVersion::V18, Shape::ServeTaskTree).is_ok());
    assert!(check_home(DataVersion::V18, Shape::Default).is_err());
  }

  /// A version 19 fixture keeps the version 18 session's id, and writes the artifact page that the bubble's link names.
  /// A version 18 fixture writes no artifact page.
  #[test]
  #[ignore = "integration"]
  fn version_19_keeps_the_version_18_session_and_adds_the_page_its_bubble_names() {
    let dir = tempfile::tempdir().unwrap();
    let v18 = dir.path().join("v18");
    let v19 = dir.path().join("v19");
    fs::create_dir_all(&v18).unwrap();
    fs::create_dir_all(&v19).unwrap();

    let before =
      write_session(DataVersion::V18, &v18).unwrap().expect("version 18 writes the fixture");
    let after =
      write_session(DataVersion::V19, &v19).unwrap().expect("version 19 writes the fixture");

    assert_eq!(after.id, before.id, "version 19 keeps the version 18 session id");
    assert!(
      !v18.join(&before.id).join(ARTIFACTS_DIR).exists(),
      "version 18 writes no artifact page"
    );
    assert!(
      bubble_text(&after.id).contains(&artifact_path(&after.id)),
      "the bubble names the page's path"
    );
    let html = fs::read_to_string(v19.join(artifact_path(&after.id))).unwrap();
    assert!(html.contains("<title>CharlieBot Debug Template</title>"), "the page is a debug page");
  }
}
