//! The `pending-wake` turn-end check: a web manager turn that ends with its task open leaves a wake.
//!
//! A wake is a Waiting on you item, a bound scheduled task with a next fire, a pending trigger, an active chat listener
//! (Slack, Discord or Feishu) on the session, or an open child that runs a run now or holds a wake itself. The reads
//! run cheapest first and stop at the first wake: the turn input, then the session metadata, then the chat listener
//! files (one read per check), then the bound scheduled tasks (one read per check, owned by `features/cron`), then the
//! triggers and the session tree. A turn's first miss blocks with the check's text; a miss after a block in the same
//! turn passes with a notice. The check reads only the turn's own events, so it keeps no state.

use std::collections::HashSet;
use std::env::VarError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::event_types::{self, TURN_HOOKS, WEB_STATUS};
use charliebot_services::FeatureContext;
use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_session_api::tree::tree_page;
use charliebot_store::TaskTreeSnapshot;
use charliebot_store::listener_files;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_triggers::triggers::{
  MAX_TRIGGER_DELAY_SECONDS, MAX_WATCH_WAIT_SECONDS, list_session_triggers,
  list_session_triggers_sync,
};
use serde::Deserialize;
use serde_json::Value;

use crate::audit::web_turn_checks_apply;
use crate::handoff::OPEN;
use crate::pending_wake_timing::{SLOW_CHECK, StepTimes};
use crate::status_record::WAITING_FIELD;

/// The check's name in the turn-end check list.
pub const PENDING_WAKE_ENTRY: &str = "pending-wake";

/// The switch that turns the direct snapshot traversal on or off.
pub const USE_DIRECT_PENDING_WAKE: &str = "USE_DIRECT_PENDING_WAKE";

/// The reason of a turn's first miss: the states a line can be in when its turn ends with the task open. The wait
/// limits come from the trigger constants, so the text follows a change to either limit.
pub(crate) fn block_reason() -> String {
  let watch_days = MAX_WATCH_WAIT_SECONDS / 86_400;
  let delay_hours = MAX_TRIGGER_DELAY_SECONDS / 3_600;
  format!(
    "pending-wake check: a turn that ends with the task open leaves the line in one of these states:\n\
     - When the work can go on now, continue it in this turn or in a delegated task.\n\
     - When a job, a restart or another session is still waited on, set a trigger \
     (`charliebot session trigger --help`): a wait with `--watch` or `--cmd` accepts up to \
     {watch_days} days ({MAX_WATCH_WAIT_SECONDS}s) and the server checks unfinished targets every \
     {delay_hours} hours without waking the session while they answer; a wait without a watch stays \
     within {delay_hours} hours ({MAX_TRIGGER_DELAY_SECONDS}s).\n\
     - When a wait on the user exists, list each one in Waiting on you.\n\
     - When the work is delivered, send it with a close request.\n\
     - When the line cannot go on, list one Waiting on you item that says the line has stopped, \
     why, and the reply that restarts it."
  )
}

/// The notice of a miss after a block in the same turn: the turn left no wake, so the line has stopped.
const NOTICE: &str =
  "pending-wake check: this turn left no wake, so the line has stopped. A reply restarts it.";

/// The state of a tree row whose run is in progress.
const RUNNING: &str = "running";
/// The rows of one session-tree page that the wake search reads.
const TREE_PAGE_LIMIT: usize = 100;

/// One row of the session tree page, with the fields the wake search reads.
#[derive(Deserialize)]
struct TreeRow {
  id: String,
  task_state: String,
  work_state: String,
  open_descendant_count: u64,
}

/// One page of the session tree.
#[derive(Deserialize)]
struct TreePage {
  items: Vec<TreeRow>,
  next_cursor: Option<String>,
}

/// Answers the check for one turn of a turn-end run.
pub async fn check_pending_wake(
  features: &Arc<FeatureContext>,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  check_pending_wake_slow_after(features, input, direct_pending_wake_enabled_from_env(), SLOW_CHECK)
    .await
}

/// Answers the check on the direct path when `direct` is set and on the legacy path otherwise. The check logs its step
/// timings when it takes at least `slow_after`.
async fn check_pending_wake_slow_after(
  features: &Arc<FeatureContext>,
  input: &TurnInput,
  direct: bool,
  slow_after: Duration,
) -> anyhow::Result<CheckResult> {
  // A read-only run cannot arm the wake: a trigger starts or schedules agent work, which the gate refuses it.
  if input.colleague_read_only || !web_turn_checks_apply(input) {
    return Ok(CheckResult::Pass);
  }
  let started = Instant::now();
  let steps = Arc::new(StepTimes::default());
  let wake = if direct {
    wake_found_blocking(features, input, Arc::clone(&steps)).await
  } else {
    wake_found(features, input, &steps).await
  };
  steps.log_if_slow(&input.session_id, started.elapsed(), slow_after);
  if wake? {
    return Ok(CheckResult::Pass);
  }
  if blocked_before(&input.turn) {
    return Ok(CheckResult::Notice(NOTICE.to_string()));
  }
  Ok(CheckResult::Block(block_reason()))
}

/// Whether the switch leaves the direct snapshot traversal on: unset means on, and `0` or `false` (any case) off.
fn direct_pending_wake_enabled_from_env() -> bool {
  direct_pending_wake_enabled_from_value(std::env::var(USE_DIRECT_PENDING_WAKE))
}

fn direct_pending_wake_enabled_from_value(value: Result<String, VarError>) -> bool {
  match value {
    Ok(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    Err(VarError::NotPresent | VarError::NotUnicode(_)) => true,
  }
}

/// Whether the turn already blocked on this check: one of its `turn_hooks` records holds the block.
fn blocked_before(turn: &[Value]) -> bool {
  turn.iter().any(|event| {
    event["type"] == TURN_HOOKS
      && event["results"].as_array().is_some_and(|results| {
        results
          .iter()
          .any(|result| result["name"] == PENDING_WAKE_ENTRY && result["result"] == "block")
      })
  })
}

/// Whether the session or an open descendant holds a wake. Each step is timed into `steps`.
async fn wake_found(
  features: &Arc<FeatureContext>,
  input: &TurnInput,
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  if steps.timed("status", || waiting_on_user(&input.status))? {
    return Ok(true);
  }
  if steps.timed("metadata", || dir_wake(features, &input.session_id))? {
    return Ok(true);
  }
  let listened = steps.timed("listeners", || listening_sessions(features))?;
  if listened.contains(&input.session_id) {
    return Ok(true);
  }
  let (scheduled, held) =
    steps.timed("bound_next_fire", || bound_fire_of(features, &input.session_id))?;
  if held
    || steps
      .timed_async("pending_triggers", pending_trigger_count(features, &input.session_id))
      .await?
      > 0
  {
    return Ok(true);
  }
  let held_runs = steps.timed("held_runs", || features.hooks.held_runs()?.held_run_reasons())?;
  subtree_holds_wake(features, &input.session_id, &scheduled, &listened, &held_runs, steps).await
}

/// The sessions that a bound scheduled task names at `now`, and whether the checked session holds a next fire: it is one
/// of them and its task is open. The read takes no session history, so the open state is read for the checked session
/// alone, and only when the read names it.
fn bound_fire_of(
  features: &Arc<FeatureContext>,
  session_id: &str,
) -> anyhow::Result<(HashSet<String>, bool)> {
  let reader = features.hooks.bound_next_fire_reader()?;
  let scheduled = reader(features, UtcDateTime::now())?;
  let held = scheduled.contains(session_id) && features.store.task_state_fast(session_id)? == OPEN;
  Ok((scheduled, held))
}

/// The direct wake answer, with every synchronous metadata, schedule, trigger and tree read on a blocking thread. The
/// time the read waits for a blocking thread is recorded first, as `blocking_pool_wait`.
async fn wake_found_blocking(
  features: &Arc<FeatureContext>,
  input: &TurnInput,
  steps: Arc<StepTimes>,
) -> anyhow::Result<bool> {
  let features = Arc::clone(features);
  let session_id = input.session_id.clone();
  let status = input.status.clone();
  let queued = Instant::now();
  tokio::task::spawn_blocking(move || {
    steps.record_since("blocking_pool_wait", queued);
    wake_found_direct(&features, &session_id, &status, &steps)
  })
  .await
  .context("join the pending-wake read")?
}

/// Whether the session or an open descendant holds a wake, read from one task-tree snapshot and no tree-page rows.
fn wake_found_direct(
  features: &Arc<FeatureContext>,
  session_id: &str,
  status: &Value,
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  if steps.timed("status", || waiting_on_user(status))? {
    return Ok(true);
  }
  if steps.timed("metadata", || dir_wake(features, session_id))? {
    return Ok(true);
  }
  let listened = steps.timed("listeners", || listening_sessions(features))?;
  if listened.contains(session_id) {
    return Ok(true);
  }
  let (scheduled, held) = steps.timed("bound_next_fire", || bound_fire_of(features, session_id))?;
  if held
    || steps.timed("pending_triggers", || pending_trigger_count_sync(features, session_id))? > 0
  {
    return Ok(true);
  }
  let snapshot = steps.timed("tree_snapshot", || features.store.task_tree_snapshot())?;
  subtree_holds_wake_direct(features, &snapshot, session_id, &scheduled, &listened, steps)
}

/// The session ids that hold a chat listener that can wake them, read from the listener files of the profile home. An
/// operator's direct-message place never wakes its session on its own, so its file does not count; every other place
/// does. The platform's hook reads the place's kind from the stored key alone.
fn listening_sessions(features: &FeatureContext) -> anyhow::Result<HashSet<String>> {
  let home = &features.store.config().charliebot_home;
  let mut sessions = HashSet::new();
  for &platform in event_types::THREAD_PLATFORM_KEYS {
    let hook =
      features.hooks.listener_platforms().find(|(name, _)| *name == platform).map(|(_, hook)| hook);
    for (key, file) in listener_files::list_listeners(home, platform)? {
      if hook.as_ref().is_some_and(|hook| hook.operator_dm_place(&key)) {
        continue;
      }
      sessions.insert(file.session_id);
    }
  }
  Ok(sessions)
}

/// Whether the turn's stored status lists a Waiting on you item. A turn with no stored status lists none.
fn waiting_on_user(status: &Value) -> anyhow::Result<bool> {
  match status.get(WAITING_FIELD) {
    None | Some(Value::Null) => Ok(false),
    Some(Value::Array(items)) => Ok(!items.is_empty()),
    Some(other) => anyhow::bail!("the turn input's status.waiting is not a list: {other}"),
  }
}

/// Whether a session's metadata holds a wake: a non-empty Waiting on you list.
fn dir_wake(features: &FeatureContext, session_id: &str) -> anyhow::Result<bool> {
  let meta = features
    .store
    .read_metadata_fresh(session_id)
    .map_err(|error| anyhow::anyhow!("read the metadata of session {session_id}: {error:?}"))?
    .with_context(|| format!("session {session_id} has no metadata"))?;
  let waiting = meta
    .extra
    .get(WEB_STATUS)
    .and_then(|status| status.get(WAITING_FIELD))
    .and_then(Value::as_array)
    .is_some_and(|items| !items.is_empty());
  Ok(waiting)
}

/// The number of a session's pending delayed triggers.
async fn pending_trigger_count(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<usize> {
  let triggers = list_session_triggers(features, session_id).await?;
  Ok(triggers.iter().filter(|trigger| trigger.status == TriggerStatus::Pending).count())
}

/// The number of a session's pending delayed triggers, read through the trigger list's blocking form.
fn pending_trigger_count_sync(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<usize> {
  let triggers = list_session_triggers_sync(features, session_id)?;
  Ok(triggers.iter().filter(|trigger| trigger.status == TriggerStatus::Pending).count())
}

/// Whether an open child of `parent_id` holds a wake, matching the inclusion rule of
/// `tree_page(include_archived=false)` without computing the page's rows. An archived parent keeps an open child only
/// while running work lives below that child; an unarchived parent keeps every open child without scanning below it.
fn subtree_holds_wake_direct(
  features: &Arc<FeatureContext>,
  snapshot: &TaskTreeSnapshot,
  parent_id: &str,
  scheduled: &HashSet<String>,
  listened: &HashSet<String>,
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  snapshot.meta(parent_id)?;
  let parent_archived = snapshot.archived(parent_id)?;
  let Some(open) = steps.timed("subtree_children", || -> anyhow::Result<Option<Vec<String>>> {
    let mut open = Vec::new();
    for child_id in snapshot.child_ids(Some(parent_id)) {
      if features.store.task_state_fast(child_id)? != OPEN {
        continue;
      }
      if features.store.task_tree_activity(child_id)?.work_state == RUNNING {
        return Ok(None);
      }
      if !parent_archived || snapshot.has_running_descendant(&features.store, child_id)? {
        open.push(child_id.clone());
      }
    }
    Ok(Some(open))
  })?
  else {
    return Ok(true);
  };
  let metadata_wake = steps.timed("subtree_metadata", || -> anyhow::Result<bool> {
    for child_id in &open {
      if dir_wake(features, child_id)?
        || scheduled.contains(child_id)
        || listened.contains(child_id)
      {
        return Ok(true);
      }
    }
    Ok(false)
  })?;
  if metadata_wake {
    return Ok(true);
  }
  let trigger_wake = steps.timed("subtree_triggers", || -> anyhow::Result<bool> {
    for child_id in &open {
      if pending_trigger_count_sync(features, child_id)? > 0 {
        return Ok(true);
      }
    }
    Ok(false)
  })?;
  if trigger_wake {
    return Ok(true);
  }
  for child_id in &open {
    if !snapshot.child_ids(Some(child_id)).is_empty()
      && subtree_holds_wake_direct(features, snapshot, child_id, scheduled, listened, steps)?
    {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether an open child of `parent_id` holds a wake. The children's pages are read to the last page unless a child
/// runs first. Then the chat listeners, the metadata and the bound scheduled tasks, the triggers and the open
/// descendants are read, each in turn over the children.
async fn subtree_holds_wake(
  features: &Arc<FeatureContext>,
  parent_id: &str,
  scheduled: &HashSet<String>,
  listened: &HashSet<String>,
  held: &[HeldRunReason],
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  let mut open = Vec::new();
  let mut cursor: Option<String> = None;
  loop {
    let value = steps
      .timed_async("subtree_page", subtree_page(features, held, parent_id, cursor.take()))
      .await?;
    let page: TreePage = serde_json::from_value(value)
      .with_context(|| format!("the session tree page of {parent_id} does not parse"))?;
    let open_rows = page.items.into_iter().filter(|row| row.task_state == OPEN);
    for row in open_rows {
      if row.work_state == RUNNING {
        return Ok(true);
      }
      open.push(row);
    }
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => break,
    }
  }
  for row in &open {
    if dir_wake(features, &row.id)? || scheduled.contains(&row.id) || listened.contains(&row.id) {
      return Ok(true);
    }
  }
  for row in &open {
    if pending_trigger_count(features, &row.id).await? > 0 {
      return Ok(true);
    }
  }
  for row in &open {
    if row.open_descendant_count > 0
      && Box::pin(subtree_holds_wake(features, &row.id, scheduled, listened, held, steps)).await?
    {
      return Ok(true);
    }
  }
  Ok(false)
}

/// One page of the children of `parent_id`, from `cursor` on, read from the session tree as the server's tree route
/// reads it, with the held runs `held` that the route shows. The page is returned as the route's JSON.
async fn subtree_page(
  features: &Arc<FeatureContext>,
  held: &[HeldRunReason],
  parent_id: &str,
  cursor: Option<String>,
) -> anyhow::Result<Value> {
  let read = Arc::clone(features);
  let parent = parent_id.to_string();
  let held = held.to_vec();
  let bytes = tokio::task::spawn_blocking(move || {
    tree_page(&read.store, &held, Some(parent.as_str()), false, TREE_PAGE_LIMIT, cursor.as_deref())
  })
  .await
  .context("join the session tree read")?
  .map_err(|error| anyhow::anyhow!("read the session tree of {parent_id}: {error:?}"))?;
  serde_json::from_slice(&bytes)
    .with_context(|| format!("the session tree page of {parent_id} does not parse"))
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;
  use std::env::VarError;
  use std::fs;

  use charliebot_core::event_types::TASK_CLOSE_REQUESTED;
  use charliebot_core::test_support::{RecordedEvents, install_events};
  use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
  use charliebot_store::{PatchTask, StoreResult, StructuralBlockers, TaskCaller};
  use serde_json::json;

  use super::*;
  use crate::test_support::Home;

  struct NoStructuralBlockers;

  impl StructuralBlockers for NoStructuralBlockers {
    fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }

    fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }
  }

  pub(super) fn turn(
    session_id: &str,
    colleague_read_only: bool,
    exit_code: i64,
    status: Value,
    turn: Vec<Value>,
  ) -> TurnInput {
    TurnInput {
      session_id: session_id.to_string(),
      run_id: "synthetic-run".to_string(),
      colleague_read_only,
      parent_approved: false,
      exit_code,
      continuation_failed: false,
      status,
      status_checked_at: None,
      status_checks: true,
      last_input_provenance: None,
      turn,
    }
  }

  /// A turn whose only event is the user message it answers.
  pub(super) fn user_turn() -> Vec<Value> {
    vec![
      json!({"type": "user", "id": "u1", "content": "go on", "received_at": "2026-11-19T10:00:00Z"}),
    ]
  }

  /// A web turn with no Waiting on you item: the input every wake case starts from.
  pub(super) fn web_turn(session_id: &str) -> TurnInput {
    turn(session_id, false, 0, json!({"goal": "a goal", "waiting": []}), user_turn())
  }

  /// The first miss of the check, as the turn-end runner records it.
  pub(super) fn block_record() -> Value {
    json!({
      "type": TURN_HOOKS,
      "id": "record-1",
      "results": [{"name": PENDING_WAKE_ENTRY, "result": "block", "reason": block_reason()}],
    })
  }

  async fn answer(home: &Home, input: &TurnInput) -> CheckResult {
    check_pending_wake(&home.features, input).await.expect("the check answers")
  }

  /// Rewrites the metadata of `session_id` after `update`.
  async fn update_metadata(
    home: &Home,
    session_id: &str,
    update: impl FnOnce(&mut SessionMetadata),
  ) {
    let mut meta = home.meta(session_id).await;
    update(&mut meta);
    let text = meta.to_json_string(&home.features.hooks.metadata_slots(), true);
    fs::write(home.features.store.metadata_path(session_id), text).expect("the metadata writes");
  }

  /// Records a run of `session_id` whose process is this test's own, so the run reads as running.
  fn running_run(home: &Home, session_id: &str) {
    let process = charliebot_core::proc_identity::read_pid_stat(std::process::id())
      .expect("the test process exists");
    let run_path = home.features.store.run_metadata_path(session_id, "run-live");
    fs::create_dir_all(run_path.parent().expect("the run directory")).expect("the run directory");
    let run = json!({
      "id": "run-live",
      "session_id": session_id,
      "kind": "work",
      "input_event_ids": [],
      "started_at": UtcDateTime::now().to_str(),
      "pid": std::process::id(),
      "pid_start": process.pid_start,
    });
    fs::write(run_path, run.to_string()).expect("the run record");
  }

  /// Writes one pending trigger for `session_id` that is due at `fire_at`, an RFC 3339 instant.
  fn add_pending_trigger_at(home: &Home, session_id: &str, trigger_id: &str, fire_at: &str) {
    let directory = home.features.store.session_dir(session_id).join("triggers");
    fs::create_dir_all(&directory).expect("the triggers directory");
    let record = json!({
      "id": trigger_id,
      "session_id": session_id,
      "fire_at": fire_at,
      "message": "wake",
      "status": "pending",
    });
    fs::write(directory.join(format!("{trigger_id}.json")), record.to_string())
      .expect("the trigger record");
  }

  /// Writes one pending trigger for `session_id` whose deadline has passed.
  fn add_pending_trigger(home: &Home, session_id: &str, trigger_id: &str) {
    add_pending_trigger_at(home, session_id, trigger_id, "2026-11-22T00:00:00Z");
  }

  #[tokio::test]
  async fn a_turn_that_leaves_no_wake_is_blocked_with_the_check_text() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason()));
  }

  /// A `--no-wake` message starts no turn, so a turn that claimed one was started by another input. The mark changes
  /// nothing: the turn blocks without a wake and passes with one.
  #[tokio::test]
  async fn a_turn_that_claimed_a_no_wake_message_is_judged_as_any_other_turn() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let mut events =
      vec![json!({"type": "agent_message", "id": "m1", "content": "fyi", "no_wake": true})];
    events.extend(user_turn());
    let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
    assert_eq!(answer(&home, &input).await, CheckResult::Block(block_reason()));
    add_pending_trigger(&home, &root, "trigger-1");
    assert_eq!(answer(&home, &input).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_miss_after_a_block_in_the_same_turn_passes_with_the_notice_only() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let mut events = user_turn();
    events.push(block_record());
    let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
    assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()));
  }

  #[tokio::test]
  async fn a_pending_trigger_of_the_session_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    add_pending_trigger(&home, &root, "t0");
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  /// A watched wait spans the seven-day watch limit, so a trigger due that far ahead still passes the check.
  #[tokio::test]
  async fn a_pending_trigger_due_at_the_seven_day_watch_limit_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let fire_at = time::OffsetDateTime::now_utc() + time::Duration::seconds(MAX_WATCH_WAIT_SECONDS);
    let fire_at = fire_at
      .format(&time::format_description::well_known::Rfc3339)
      .expect("the fire time formats");
    add_pending_trigger_at(&home, &root, "t-watch", &fire_at);
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  /// The reason names the watch and delay limits from the trigger constants, not the four-hour trigger.
  #[test]
  fn the_block_reason_states_the_limits_from_the_trigger_constants() {
    let reason = block_reason();
    let watch_days = MAX_WATCH_WAIT_SECONDS / 86_400;
    let delay_hours = MAX_TRIGGER_DELAY_SECONDS / 3_600;
    let watch_limit = format!("up to {watch_days} days ({MAX_WATCH_WAIT_SECONDS}s)");
    let check_interval = format!("every {delay_hours} hours");
    let delay_limit = format!("within {delay_hours} hours ({MAX_TRIGGER_DELAY_SECONDS}s)");
    assert!(
      !reason.contains("fires within four hours"),
      "the reason names the four-hour trigger: {reason}"
    );
    let expected = [
      "--watch",
      "--cmd",
      "without a watch",
      watch_limit.as_str(),
      check_interval.as_str(),
      delay_limit.as_str(),
    ];
    for text in expected {
      assert!(reason.contains(text), "the reason lacks {text:?}: {reason}");
    }
  }

  #[tokio::test]
  async fn a_running_worker_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "worker").await;
    running_run(&home, &worker);
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_worker_holding_a_trigger_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "worker").await;
    add_pending_trigger(&home, &worker, "t0");
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_worker_listing_waiting_on_you_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "worker").await;
    update_metadata(&home, &worker, |meta| {
      meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
    })
    .await;
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_reparented_child_wake_is_visible_to_tree_page_and_pending_wake() {
    let home = Home::new();
    let old_parent = home.manager("old-parent", None).await;
    let new_parent = home.manager("new-parent", None).await;
    let child = home.worker(&old_parent, "moving-child").await;
    update_metadata(&home, &child, |meta| {
      meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
    })
    .await;

    assert_eq!(answer(&home, &web_turn(&new_parent)).await, CheckResult::Block(block_reason()));

    home
      .features
      .store
      .patch_task(
        &child,
        PatchTask { task_parent_id: Some(Some(new_parent.clone())), ..PatchTask::default() },
        TaskCaller::Operator,
        &NoStructuralBlockers,
      )
      .await
      .expect("the child reparents");

    let page = tree_page(&home.features.store, &[], Some(&new_parent), true, 100, None)
      .expect("the tree page reads");
    let page: Value = serde_json::from_slice(&page).expect("the tree page is JSON");
    assert!(
      page["items"].as_array().unwrap().iter().any(|row| row["id"] == child),
      "the new parent's page includes the moved child"
    );
    assert_eq!(answer(&home, &web_turn(&new_parent)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn the_subtree_page_of_a_parent_with_a_held_child_carries_the_childs_held_reason() {
    let home = Home::new();
    let parent = home.manager("held-parent", None).await;
    let child = home.worker(&parent, "held-child").await;
    let reason = HeldRunReason {
      session_id: child.clone(),
      run_id: "run-1".to_string(),
      held_reason: "waits for its turn: 0 held runs ahead; checked every 5 minutes".to_string(),
    };
    let page = subtree_page(&home.features, std::slice::from_ref(&reason), &parent, None)
      .await
      .expect("the subtree page reads");
    let row = page["items"]
      .as_array()
      .unwrap()
      .iter()
      .find(|row| row["id"] == child)
      .expect("the held child is a row of its parent's page");
    assert_eq!(row["held_reason"], reason.held_reason);
  }

  #[tokio::test]
  async fn an_open_child_manager_holding_a_running_worker_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let manager = home.child(&root, "manager").await;
    let grandchild = home.worker(&manager, "grandchild").await;
    running_run(&home, &grandchild);
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_waiting_on_you_item_of_the_turn_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let input = turn(
      &root,
      false,
      0,
      json!({"goal": "a goal", "waiting": [{"text": "an answer"}]}),
      user_turn(),
    );
    assert_eq!(answer(&home, &input).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_close_request_a_thread_and_a_turn_that_exited_1_pass() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let mut close = user_turn();
    close.push(json!({"type": TASK_CLOSE_REQUESTED, "id": "c1"}));
    let cases = [
      ("a close request in this turn", turn(&root, false, 0, json!({"waiting": []}), close)),
      ("a colleague-started thread", turn(&root, true, 0, json!({"waiting": []}), user_turn())),
      ("a turn that exited 1", turn(&root, false, 1, json!({"waiting": []}), user_turn())),
    ];
    for (label, input) in cases {
      assert_eq!(answer(&home, &input).await, CheckResult::Pass, "{label}");
    }
  }

  #[tokio::test]
  async fn a_failed_continuation_that_leaves_no_wake_gets_the_second_miss_notice() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let mut events = user_turn();
    events.push(json!({
      "type": TURN_HOOKS,
      "id": "record-1",
      "results": [{"name": PENDING_WAKE_ENTRY, "result": "block", "reason": "pending-wake check: blocked"}],
    }));
    let mut input = turn(&root, false, 1, json!({"goal": "a goal", "waiting": []}), events);
    input.continuation_failed = true;
    assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()));
  }

  #[tokio::test]
  async fn a_running_101st_child_on_the_last_page_passes() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    for index in 0..101 {
      home.seed_worker(&format!("child-{index:03}"), Some(&root));
    }
    running_run(&home, "child-100");
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn an_open_idle_101st_child_on_the_last_page_blocks() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    for index in 0..101 {
      home.seed_worker(&format!("child-{index:03}"), Some(&root));
    }
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason()));
  }

  pub(super) async fn close_task(home: &Home, session_id: &str) {
    home.append(session_id, json!({"type": "task_closed", "outcome": "completed"})).await;
  }

  /// A closed root, its open child and the child's closed but running worker: the child is archived only by inheritance.
  pub(super) async fn archived_open_child_case() -> (Home, String, String) {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    let grandchild = home.worker(&child, "grandchild").await;
    close_task(&home, &grandchild).await;
    close_task(&home, &root).await;
    running_run(&home, &grandchild);
    (home, root, child)
  }

  #[tokio::test]
  async fn an_archived_open_child_with_a_running_closed_descendant_keeps_its_own_wakes() {
    for wake in ["waiting", "trigger", "schedule"] {
      let (home, root, child) = archived_open_child_case().await;
      match wake {
        "waiting" => {
          update_metadata(&home, &child, |meta| {
            meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
          })
          .await;
        }
        "trigger" => add_pending_trigger(&home, &child, "t0"),
        _ => {}
      }
      let scheduled =
        if wake == "schedule" { HashSet::from([child.clone()]) } else { HashSet::new() };
      let listened = HashSet::new();
      let snapshot = home.features.store.task_tree_snapshot().expect("the tree snapshot builds");
      let steps = StepTimes::default();
      let direct =
        subtree_holds_wake_direct(&home.features, &snapshot, &root, &scheduled, &listened, &steps)
          .expect("the direct subtree answers");
      let legacy = subtree_holds_wake(&home.features, &root, &scheduled, &listened, &[], &steps)
        .await
        .expect("the tree-page subtree answers");
      assert_eq!(direct, legacy, "{wake}: the direct and tree-page inclusion rules differ");
      assert!(direct, "{wake}: the retained archived child's own wake is read");
      if wake != "schedule" {
        assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass, "{wake}");
      }
    }
  }

  #[tokio::test]
  async fn an_archived_open_child_without_running_descendant_is_skipped() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    update_metadata(&home, &child, |meta| {
      meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
    })
    .await;
    close_task(&home, &root).await;
    let snapshot = home.features.store.task_tree_snapshot().expect("the tree snapshot builds");
    let scheduled = HashSet::new();
    let listened = HashSet::new();
    let steps = StepTimes::default();
    let direct =
      subtree_holds_wake_direct(&home.features, &snapshot, &root, &scheduled, &listened, &steps)
        .expect("the direct subtree answers");
    let legacy = subtree_holds_wake(&home.features, &root, &scheduled, &listened, &[], &steps)
      .await
      .expect("the tree-page subtree answers");
    assert_eq!(direct, legacy, "the direct and tree-page archived-child filters differ");
    assert!(!direct);
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason()));
  }

  #[tokio::test]
  async fn an_unarchived_parent_pays_for_no_descendant_activity_scan() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    let grandchild = home.worker(&child, "grandchild").await;
    close_task(&home, &grandchild).await;
    let calls = home.features.store.task_tree_activity_call_count();
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason()));
    assert_eq!(
      home.features.store.task_tree_activity_call_count() - calls,
      1,
      "only the open child itself is read"
    );
  }

  #[tokio::test]
  async fn the_direct_check_returns_while_the_tree_rows_lock_is_held() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let store = std::sync::Arc::clone(&home.features.store);
    let (acquired_send, acquired) = std::sync::mpsc::channel();
    let (release_send, release) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
      let _held = store.lock_tree_rows_for_test();
      acquired_send.send(()).expect("the acquisition is reported");
      let _ = release.recv();
    });
    acquired
      .recv_timeout(std::time::Duration::from_secs(1))
      .expect("the holder takes the tree rows lock");
    let locks = home.features.store.tree_rows_lock_count();
    let result =
      tokio::time::timeout(std::time::Duration::from_secs(1), answer(&home, &web_turn(&root)))
        .await
        .expect("the check answers within one second");
    assert_eq!(result, CheckResult::Block(block_reason()));
    assert_eq!(home.features.store.tree_rows_lock_count(), locks);
    drop(release_send);
    holder.join().expect("the lock holder finishes");
  }

  #[tokio::test]
  async fn a_trigger_record_without_a_status_reads_as_pending() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let directory = home.features.store.session_dir(&root).join("triggers");
    fs::create_dir_all(&directory).expect("the triggers directory");
    let record = json!({
      "id": "t0",
      "session_id": &root,
      "fire_at": "2026-11-22T00:00:00Z",
      "message": "wake",
    });
    fs::write(directory.join("t0.json"), record.to_string()).expect("the trigger record");
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
  }

  #[tokio::test]
  async fn an_unreadable_triggers_directory_fails_the_check() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    fs::write(home.features.store.session_dir(&root).join("triggers"), "not a directory")
      .expect("the trigger path");
    assert!(check_pending_wake(&home.features, &web_turn(&root)).await.is_err());
  }

  #[tokio::test]
  async fn the_legacy_page_path_still_finds_a_wake() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    add_pending_trigger(&home, &root, "t0");
    assert!(
      wake_found(&home.features, &web_turn(&root), &StepTimes::default())
        .await
        .expect("the legacy path answers")
    );
  }

  /// The events a check logged under `name`, each as its recorded fields with the Debug quotes removed.
  fn logged(events: &[BTreeMap<String, String>], name: &str) -> Vec<BTreeMap<String, String>> {
    let unquoted = |value: &String| value.trim_matches('"').to_string();
    events
      .iter()
      .filter(|event| event.get("message").map(unquoted).as_deref() == Some(name))
      .map(|event| event.iter().map(|(key, value)| (key.clone(), unquoted(value))).collect())
      .collect()
  }

  /// The step names of the `pending_wake_step` events, in the order they were logged.
  fn logged_steps(events: &[BTreeMap<String, String>]) -> Vec<String> {
    logged(events, "pending_wake_step").iter().map(|event| event["step"].clone()).collect()
  }

  #[tokio::test]
  async fn a_slow_check_logs_its_total_and_each_step_it_ran() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));

    let answered =
      check_pending_wake_slow_after(&home.features, &web_turn(&root), true, Duration::ZERO)
        .await
        .expect("the check answers");

    assert_eq!(answered, CheckResult::Block(block_reason()));
    let events = recorded.events();
    assert_eq!(
      logged_steps(&events),
      [
        "blocking_pool_wait",
        "status",
        "metadata",
        "listeners",
        "bound_next_fire",
        "pending_triggers",
        "tree_snapshot",
        "subtree_children",
        "subtree_metadata",
        "subtree_triggers",
      ]
    );
    let totals = logged(&events, "pending_wake_slow");
    assert_eq!(totals.len(), 1, "one total line per slow check");
    assert_eq!(totals[0]["session"], root);
  }

  #[tokio::test]
  async fn a_check_under_the_slow_threshold_logs_no_step() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));

    assert_eq!(
      check_pending_wake(&home.features, &web_turn(&root)).await.expect("the check answers"),
      CheckResult::Block(block_reason())
    );

    assert!(logged_steps(&recorded.events()).is_empty());
  }

  #[test]
  fn the_direct_switch_is_on_unless_it_reads_zero_or_false() {
    assert!(direct_pending_wake_enabled_from_value(Err(VarError::NotPresent)));
    assert!(direct_pending_wake_enabled_from_value(Ok("1".to_string())));
    assert!(!direct_pending_wake_enabled_from_value(Ok("0".to_string())));
    assert!(!direct_pending_wake_enabled_from_value(Ok(" FALSE ".to_string())));
  }
}

#[cfg(test)]
#[path = "pending_wake_listener_tests.rs"]
mod listener_tests;
