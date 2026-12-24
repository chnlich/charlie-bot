//! The server-start sweep of seed-copied Goals. Before the seed learned the Goal form, it copied a manager's first
//! input message or its whole task text into `web_status.goal`, and nothing asked the manager to replace it. This
//! pass clears each stored Goal that the seed copied, back to the not-set state the Goal row and the turn-end check
//! read. A Goal stays when a manager could have written it: a `web_status` write whose changed list names Goal inside
//! a run's span is a `web status set` the turn ran; a seed copy is a Goal-only `web_status` write outside a run's
//! span; every Goal that matches no input text and no shape-failing task Goal stays; and every Goal of a closed or
//! archived session stays.
//!
//! The pass is idempotent — a cleared Goal is no longer stored, so a second start finds nothing to clear — adds no
//! persisted marker, runs as a background service that returns at spawn, wakes no session and marks none unread.

use charliebot_core::off_worker::off_worker;
use std::sync::Mutex;

use charliebot_core::event_types::{INPUT_EVENT_TYPES, WEB_STATUS, WEB_STATUS_CHANGED};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::CompactValue;
use charliebot_store::RunRecord;
use charliebot_store::SharedChatEvent;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use charliebot_store::task_goal;
use charliebot_tasks::task_input_prompt::input_text;
use futures_util::future::BoxFuture;
use serde_json::{Map, json};
use tokio::task::JoinHandle;

use super::label;
use super::stored::{OWNER, STATUS_FIELD, payload_of};
use crate::status_record::{GOAL_FIELD, read_stored};

/// The service's one sweep task. Starting creates it, and stopping cancels and drains it.
#[derive(Default)]
pub struct GoalSweep {
  task: Mutex<Option<JoinHandle<()>>>,
}

impl Service for GoalSweep {
  fn name(&self) -> &'static str {
    "goal_sweep"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = ctx.features;
      *self.task.lock().expect("the goal sweep task lock is never poisoned") =
        Some(tokio::spawn(async move {
          match sweep_copied_goals(&features).await {
            Ok(cleared) => tracing::info!(cleared, "goal_sweep_done"),
            Err(error) => tracing::warn!(error = %format!("{error:#}"), "goal_sweep_failed"),
          }
        }));
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the goal sweep task lock is never poisoned").take();
      let Some(task) = task else {
        return Ok(());
      };
      cancel_and_wait(task).await?;
      Ok(())
    })
  }
}

/// Clear the seed-copied Goal of every open manager session, and answer how many Goals the pass cleared. One
/// session's failure is logged and skipped; the pass goes on.
pub async fn sweep_copied_goals(features: &FeatureContext) -> anyhow::Result<usize> {
  let metas = features.store.list_sessions_readonly(SessionStatus::Active)?;
  let mut cleared = 0;
  for meta in &metas {
    match sweep_one(features, meta).await {
      Ok(true) => cleared += 1,
      Ok(false) => {}
      Err(error) => {
        tracing::warn!(session = %meta.id, error = %format!("{error:#}"), "goal_sweep_session_failed")
      }
    }
  }
  Ok(cleared)
}

/// Whether `meta`'s session holds a seed-copied Goal, and when it does, clear it. Answers whether a Goal was cleared.
async fn sweep_one(features: &FeatureContext, meta: &SessionMetadata) -> anyhow::Result<bool> {
  if meta.profile != TaskProfile::Manager {
    return Ok(false);
  }
  let Some(status) = read_stored(meta)? else { return Ok(false) };
  let Some(goal) = status.goal else { return Ok(false) };
  // A closed session keeps its Goal, whatever the seed wrote.
  if features.store.task_state(&meta.id)? != "open" {
    return Ok(false);
  }
  if !seed_copied_goal(features, meta, &goal).await? {
    return Ok(false);
  }
  clear_goal(features, &meta.id, &goal).await
}

/// Whether `goal` is one the seed copied: a Goal-only `web_status` event wrote it outside every run's span, and it
/// equals the text of one of the session's input events or the task text's Goal that fails the form for its shape. A
/// Goal-changing write inside a run's span is a `web status set` the turn ran, so the Goal stays even if that set also
/// changed another status field.
async fn seed_copied_goal(
  features: &FeatureContext,
  meta: &SessionMetadata,
  goal: &str,
) -> anyhow::Result<bool> {
  let events = features.store.load_all_facts_shared_sync(&meta.id)?;
  let malformed_task_goal = malformed_task_goal(meta);
  let mut seed_goal_writes = Vec::new();
  let mut goal_writes = Vec::new();
  let mut input_match = false;
  off_worker(|| {
    for event in events.iter() {
      let kind = event.get("type").and_then(CompactValue::as_str).unwrap_or_default();
      if kind == WEB_STATUS && written_goal(event) == Some(goal) {
        let timestamp = event.get("timestamp").and_then(CompactValue::as_str);
        if changed_only_goal(event) {
          seed_goal_writes.push(timestamp);
        }
        if changed_goal(event) {
          goal_writes.push(timestamp);
        }
      } else if INPUT_EVENT_TYPES.contains(&kind)
        && input_text(&event.to_value(), None).trim() == goal
      {
        input_match = true;
      }
    }
  });
  if seed_goal_writes.is_empty() || !(input_match || malformed_task_goal.as_deref() == Some(goal)) {
    return Ok(false);
  }
  Ok(!goal_set_during_a_run(features, meta, &goal_writes)?)
}

/// Whether a `web_status` write of the Goal landed inside a run's span — at or after its `started_at` and at or before
/// its `ended_at`, with no end while the run still runs. Only `web status set` writes there: the seed writes its Goal
/// while the next run's launch snapshot assembles, before that run's `started_at`.
fn goal_set_during_a_run(
  features: &FeatureContext,
  meta: &SessionMetadata,
  writes: &[Option<&str>],
) -> anyhow::Result<bool> {
  let times: Vec<UtcDateTime> =
    writes.iter().flatten().filter_map(|text| UtcDateTime::parse(text).ok()).collect();
  if times.is_empty() {
    return Ok(false);
  }
  let runs = features.store.list_run_records_sync(&meta.id)?;
  Ok(times.iter().any(|at| runs.iter().any(|run| run_covers(run, *at))))
}

/// Whether `at` falls inside the run's span. A run that never launched has no span.
fn run_covers(run: &RunRecord, at: UtcDateTime) -> bool {
  run.started_at.is_some_and(|started| started <= at)
    && run.ended_at.is_none_or(|ended| at <= ended)
}

/// Whether the event's `web_status_changed` names the Goal, as a seed write or a status set that stored the Goal.
fn changed_goal(event: &SharedChatEvent) -> bool {
  event
    .get(WEB_STATUS_CHANGED)
    .and_then(CompactValue::as_array)
    .is_some_and(|changed| changed.iter().any(|field| field.as_str() == Some(GOAL_FIELD)))
}

/// Whether the event's `web_status_changed` names only the Goal, the signature of a seed write.
fn changed_only_goal(event: &SharedChatEvent) -> bool {
  event
    .get(WEB_STATUS_CHANGED)
    .and_then(CompactValue::as_array)
    .is_some_and(|changed| changed.len() == 1 && changed[0].as_str() == Some(GOAL_FIELD))
}

/// The Goal the event's status payload holds.
fn written_goal(event: &SharedChatEvent) -> Option<&str> {
  event.get(WEB_STATUS)?.get(GOAL_FIELD)?.as_str()
}

/// The task Goal the old seed copied whole when it failed the form for its shape — several lines or a Markdown
/// heading, whatever its length.
fn malformed_task_goal(meta: &SessionMetadata) -> Option<String> {
  task_goal::goal_of_task(meta.task.as_ref())
    .filter(|goal| task_goal::goal_form_breaks(goal).fails_for_shape())
}

/// Clear `expected` from the session's stored Goal under the control lock, and record one `web_status` event. A
/// session whose stored Goal changed since the scan keeps the newer value and answers `false`.
async fn clear_goal(
  features: &FeatureContext,
  session_id: &str,
  expected: &str,
) -> anyhow::Result<bool> {
  let guard = features.store.control_lock().await;
  let fresh = features.store.load_task_meta(session_id).await?;
  let Some(mut status) = read_stored(&fresh)? else { return Ok(false) };
  if status.goal.as_deref() != Some(expected) {
    return Ok(false);
  }
  // A manager may have stored this same text after the first scan. Goal writes persist their event under the same
  // control lock, so this check sees the write before deciding to clear it.
  if !seed_copied_goal(features, &fresh, expected).await? {
    return Ok(false);
  }
  status.goal = None;
  status.updated_at = UtcDateTime::now();
  let payload = payload_of(&status);
  let values = Map::from_iter([(STATUS_FIELD.to_string(), payload.clone())]);
  features.store.update_task_slot_fields_locked(&guard, session_id, OWNER, values).await?;
  features
    .store
    .persist_and_broadcast_locked(
      &guard,
      session_id,
      json!({
        "type": WEB_STATUS,
        "content": format!("Status updated: {}", label(GOAL_FIELD)),
        WEB_STATUS: payload,
        WEB_STATUS_CHANGED: [GOAL_FIELD],
      }),
    )
    .await?;
  guard.release().await?;
  tracing::info!(session = %session_id, "goal_sweep_cleared");
  Ok(true)
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::TaskSpec;
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::json;

  use super::*;
  use crate::status_record::WebStatus;
  use crate::test_support::Home;
  use crate::test_support::id_of;
  use crate::test_support::user_event;

  /// Write `goal` into the session's stored status and record the goal-only `web_status` event the seed wrote, as the
  /// status set path does for a goal-only patch. A Goal that fails the form cannot pass `set_status`, so the fixtures
  /// of the old seed's copies write the record directly.
  async fn write_goal(home: &Home, session_id: &str, goal: &str) {
    let features = &home.features;
    let guard = features.store.control_lock().await;
    let fresh = features.store.load_task_meta(session_id).await.expect("the meta reads");
    let mut status = read_stored(&fresh).expect("the status reads").unwrap_or_else(|| WebStatus {
      keep_improving: false,
      goal: None,
      now: None,
      waiting: Vec::new(),
      remaining: Vec::new(),
      updated_at: UtcDateTime::now(),
      confirmed_at: None,
    });
    status.goal = Some(goal.to_string());
    status.updated_at = UtcDateTime::now();
    let payload = payload_of(&status);
    let values = Map::from_iter([(STATUS_FIELD.to_string(), payload.clone())]);
    features
      .store
      .update_task_slot_fields_locked(&guard, session_id, OWNER, values)
      .await
      .expect("the status writes");
    drop(guard);
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": WEB_STATUS,
          "content": format!("Status updated: {}", label(GOAL_FIELD)),
          WEB_STATUS: payload,
          WEB_STATUS_CHANGED: [GOAL_FIELD],
        }),
      )
      .await
      .expect("the event records");
  }

  /// A manager node under `parent` whose task text is `task_text`.
  async fn manager_with_task(
    home: &Home,
    parent: Option<&str>,
    name: &str,
    task_text: &str,
  ) -> String {
    let request = CreateTask {
      request_id: format!("sweep-{name}"),
      task_parent_id: parent.map(str::to_string),
      profile: TaskProfile::Manager,
      task: Some(TaskSpec { goal: task_text.to_string(), ..TaskSpec::default() }),
      name: Some(name.to_string()),
      backend: None,
      group: None,
      session_id: None,
    };
    let meta = home
      .features
      .store
      .create_task(request, TaskCaller::Operator, Map::new())
      .await
      .expect("the task is created");
    meta.id
  }

  /// The Goal the session's stored status holds.
  async fn stored_goal(home: &Home, session_id: &str) -> Option<String> {
    read_stored(&home.meta(session_id).await)
      .expect("the status reads")
      .and_then(|status| status.goal)
  }

  #[tokio::test]
  async fn a_copied_input_message_is_cleared() {
    let home = Home::new();
    let sid = home.manager("kickoff", None).await;
    home.append(&sid, user_event("Run the nightly sweep across every shard")).await;
    write_goal(&home, &sid, "Run the nightly sweep across every shard").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 1);
    assert_eq!(stored_goal(&home, &sid).await, None, "the copied Goal is the not-set state");
    let events = home.events(&sid);
    assert_eq!(
      events.iter().filter(|event| event["type"] == WEB_STATUS).count(),
      2,
      "the clear records one event"
    );
    assert_eq!(events.last().expect("an event")[WEB_STATUS_CHANGED], json!([GOAL_FIELD]));
  }

  #[tokio::test]
  async fn a_copied_short_input_message_is_cleared() {
    let home = Home::new();
    let sid = home.manager("short", None).await;
    home.append(&sid, user_event("hi")).await;
    write_goal(&home, &sid, "hi").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 1);
    assert_eq!(stored_goal(&home, &sid).await, None);
  }

  #[tokio::test]
  async fn a_copied_child_report_is_cleared() {
    let home = Home::new();
    let parent = home.manager("parent", None).await;
    let child = home.worker(&parent, "child").await;
    let sid = home.manager("report", None).await;
    home
      .append(
        &sid,
        json!({
          "type": "child_report",
          "child_session_id": child,
          "outcome": "completed",
          "summary": "the sweep finished",
        }),
      )
      .await;
    let report = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "child_report")
      .expect("the report event is in the log");
    let report_text = input_text(&report, None);
    write_goal(&home, &sid, report_text.trim()).await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 1);
    assert_eq!(stored_goal(&home, &sid).await, None);
  }

  #[tokio::test]
  async fn a_copied_task_document_goal_is_cleared() {
    let home = Home::new();
    let task_text = "## 目标\n修正评测流程。\n第二行要求。";
    let sid = manager_with_task(&home, None, "doc", task_text).await;
    write_goal(&home, &sid, task_text).await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 1);
    assert_eq!(stored_goal(&home, &sid).await, None);
  }

  #[tokio::test]
  async fn a_manager_written_goal_stays() {
    let home = Home::new();
    let sid = home.manager("own", None).await;
    home.append(&sid, user_event("a kickoff that is not the goal")).await;
    write_goal(&home, &sid, "Deliver the panel by Friday").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("Deliver the panel by Friday"));
  }

  #[tokio::test]
  async fn a_manager_written_goal_stays_when_task_text_has_a_heading() {
    let home = Home::new();
    let sid = manager_with_task(
      &home,
      None,
      "malformed-task",
      "## Goal\n# Kickoff heading\nDetails follow.",
    )
    .await;
    write_goal(&home, &sid, "Deliver the panel by Friday").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("Deliver the panel by Friday"));
  }

  #[tokio::test]
  async fn a_valid_task_text_goal_stays() {
    let home = Home::new();
    let sid = manager_with_task(&home, None, "valid", "## Goal\nShip the panel.").await;
    write_goal(&home, &sid, "Ship the panel.").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("Ship the panel."));
  }

  #[tokio::test]
  async fn a_long_manager_written_goal_stays() {
    let home = Home::new();
    let sid = home.manager("long", None).await;
    let goal = "x".repeat(425);
    write_goal(&home, &sid, &goal).await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some(goal.as_str()));
  }

  #[tokio::test]
  async fn a_goal_no_goal_only_event_wrote_stays() {
    let home = Home::new();
    let sid = home.manager("mixed", None).await;
    home.append(&sid, user_event("the kickoff text")).await;
    // A set that changed the Goal beside another field is no seed copy, whatever the text.
    crate::status::set_status(
      &home.features,
      &sid,
      r#"{"goal": "the kickoff text", "now": "Running"}"#,
    )
    .await
    .expect("the set stores");

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("the kickoff text"));
  }

  #[tokio::test]
  async fn a_goal_the_manager_set_to_an_input_text_stays() {
    let home = Home::new();
    let sid = home.manager("own-copy", None).await;
    let input = home.append(&sid, user_event("the kickoff text")).await;
    write_goal(&home, &sid, "the kickoff text").await;
    // The manager's own set ran inside its turn, so the run's span covers the set's event.
    let started = UtcDateTime::now().to_str();
    home.launch_run(&sid, "run-1", &[id_of(&input)], &started);
    crate::status::set_status(
      &home.features,
      &sid,
      r#"{"goal": "the kickoff text", "now": "Still working"}"#,
    )
    .await
    .expect("the set stores");
    let set = home
      .events(&sid)
      .into_iter()
      .rev()
      .find(|event| event["type"] == WEB_STATUS)
      .expect("the manager's status set is recorded");
    assert_eq!(set[WEB_STATUS_CHANGED], json!([GOAL_FIELD, "now"]));
    home.end_run(&sid, "run-1", &UtcDateTime::now().to_str());

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the first sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("the kickoff text"));
    assert_eq!(sweep_copied_goals(&home.features).await.expect("the second sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("the kickoff text"));
  }

  #[tokio::test]
  async fn a_goal_written_after_the_sweep_scan_stays() {
    let home = Home::new();
    let sid = home.manager("interleaved-own-copy", None).await;
    let input = home.append(&sid, user_event("the kickoff text")).await;
    write_goal(&home, &sid, "the kickoff text").await;
    let meta = home.meta(&sid).await;
    assert!(
      seed_copied_goal(&home.features, &meta, "the kickoff text").await.expect("the scan runs")
    );

    let started = UtcDateTime::now().to_str();
    home.launch_run(&sid, "run-1", &[id_of(&input)], &started);
    crate::status::set_status(
      &home.features,
      &sid,
      r#"{"goal": "the kickoff text", "now": "Still working"}"#,
    )
    .await
    .expect("the manager's set stores");
    home.end_run(&sid, "run-1", &UtcDateTime::now().to_str());

    assert!(
      !clear_goal(&home.features, &sid, "the kickoff text").await.expect("the clear rechecks")
    );
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("the kickoff text"));
  }

  #[tokio::test]
  async fn a_goal_only_write_outside_every_run_span_is_cleared() {
    let home = Home::new();
    let sid = home.manager("gap", None).await;
    home.launch_run(&sid, "run-1", &[], "2020-01-01T00:00:00Z");
    home.end_run(&sid, "run-1", "2020-01-01T00:10:00Z");
    home.append(&sid, user_event("the kickoff text")).await;
    write_goal(&home, &sid, "the kickoff text").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 1);
    assert_eq!(stored_goal(&home, &sid).await, None);
  }

  #[tokio::test]
  async fn a_closed_session_keeps_its_copied_goal() {
    let home = Home::new();
    let sid = home.manager("closed", None).await;
    home.append(&sid, user_event("the kickoff text")).await;
    write_goal(&home, &sid, "the kickoff text").await;
    home
      .append(&sid, json!({"type": "task_closed", "outcome": "completed", "summary": "done"}))
      .await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("the kickoff text"));
  }

  #[tokio::test]
  async fn a_worker_and_a_goal_less_manager_are_untouched() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "worker").await;
    home.append(&worker, user_event("worker kickoff")).await;
    write_goal(&home, &worker, "worker kickoff").await;
    let bare = home.manager("bare", None).await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the sweep runs"), 0);
    assert_eq!(stored_goal(&home, &worker).await.as_deref(), Some("worker kickoff"));
    assert_eq!(stored_goal(&home, &bare).await, None);
  }

  #[tokio::test]
  async fn a_second_sweep_changes_nothing() {
    let home = Home::new();
    let sid = home.manager("twice", None).await;
    home.append(&sid, user_event("the kickoff text")).await;
    write_goal(&home, &sid, "the kickoff text").await;

    assert_eq!(sweep_copied_goals(&home.features).await.expect("the first sweep runs"), 1);
    let events_after_first = home.events(&sid).len();
    assert_eq!(sweep_copied_goals(&home.features).await.expect("the second sweep runs"), 0);
    assert_eq!(home.events(&sid).len(), events_after_first, "the second start appends nothing");
  }
}
