//! The post-reply deadline hint in process: a `web reply` submission posts through the real routes of a synthetic
//! home, and the hint the verb prints after the post reads that home's trigger and cron files. The model read is a
//! stub verdict and no server process runs.

use std::fs;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::{CONFIG_D_DIR_NAME, CRON_D_DIR_NAME, sessions_dir_in};
use charliebot_store::layout;
use charliebot_tasks::reply_deadline;
use serde_json::{Value, json};

use crate::reply_probe::ReplyRead;
use crate::reply_verb::test_calls::InProcess;
use crate::reply_verb::{Outcome, run};
use crate::test_support::Home;

/// A date every run finds in the future, so the hint names a scheduled task.
const FAR_DATE: &str = "2099-01-09";

/// The stub backend's read: a verdict with no findings, so the submission posts on its first try.
fn clean_read(_: &Value) -> Result<ReplyRead, CliExit> {
  Ok(ReplyRead::Verdict {
    backend: "stub-backend".to_string(),
    answer: "(1) none".to_string(),
    findings: Vec::new(),
  })
}

fn no_digest(_: &str) -> bool {
  false
}

/// One `web reply` submission of `text` through the home's real routes.
async fn post(home: &Home, session_id: &str, text: &str) {
  let calls = InProcess { home, fail_on: None };
  let mut read = clean_read;
  let mut digest = no_digest;
  let outcome =
    run(&calls, &mut read, &mut digest, session_id, text, None).expect("the reply posts");
  assert!(matches!(outcome, Outcome::Posted(_)), "the reply posts, it does not hold");
}

/// The hint the verb prints after `post`, read from the home's own files as the verb reads them.
fn hint(home: &Home, session_id: &str, text: &str) -> Option<String> {
  reply_deadline::hint(&home.features.store.config().charliebot_home, session_id, text)
}

/// A pending trigger record of the session, as `trigger_files` serializes one.
fn write_pending_trigger(home: &Home, session_id: &str) {
  let home_path = &home.features.store.config().charliebot_home;
  let session_dir = sessions_dir_in(home_path).join(session_id);
  let dir = layout::triggers_dir(&session_dir);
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

/// A cron task file binding `session_id`, as `config.d/cron.d/*.yaml` holds one.
fn write_cron_task(home: &Home, name: &str, session_id: &str, enabled: &str) {
  let dir =
    home.features.store.config().charliebot_home.join(CONFIG_D_DIR_NAME).join(CRON_D_DIR_NAME);
  fs::create_dir_all(&dir).expect("the cron directory is created");
  fs::write(dir.join(name), format!("session_id: {session_id}\nenabled: {enabled}\n"))
    .expect("the cron file is written");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_uncovered_future_date_hints_and_each_cover_reads_as_covered() {
  let home = Home::new();
  let text = format!("I will check back on {FAR_DATE}.");

  // No pending trigger and no bound task: the hint names the date and the scheduled task.
  let uncovered = home.manager("uncovered", None).await;
  post(&home, &uncovered, &text).await;
  let line = hint(&home, &uncovered, &text).expect("the uncovered date hints");
  assert!(line.contains(FAR_DATE), "{line}");
  assert!(line.contains("scheduled task"), "{line}");

  // A pending trigger of the session covers the date.
  let triggered = home.manager("triggered", None).await;
  post(&home, &triggered, &text).await;
  write_pending_trigger(&home, &triggered);
  assert_eq!(hint(&home, &triggered, &text), None);

  // An enabled task bound to the session covers the date; a disabled one does not.
  let bound = home.manager("bound", None).await;
  post(&home, &bound, &text).await;
  write_cron_task(&home, "paused.yaml", &bound, "false");
  assert!(hint(&home, &bound, &text).is_some(), "a disabled task does not cover");
  write_cron_task(&home, "enabled.yaml", &bound, "true");
  assert_eq!(hint(&home, &bound, &text), None);
}
