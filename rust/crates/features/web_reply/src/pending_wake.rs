//! The `pending-wake` turn-end check: a web manager turn that ends with its task open leaves a wake.
//!
//! A running descendant, a queued run that can still start, a pending trigger or a bound next fire
//! keeps the line active. On a marked line a trigger with no watch target only waits for a time and
//! keeps nothing active. Outside continuous improvement, a waiting item or chat listener also counts.
//! A second miss on a marked line arms the trigger service's idle check, which looks at the managers
//! above at once and at the session itself later (`triggers/idle.rs` sets the time). Other lines get
//! the stop notice.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::env_switch;
use charliebot_core::event_types::{self, TURN_HOOKS, WEB_STATUS};
use charliebot_services::FeatureContext;
use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_services::quota_paced::line_marked;
use charliebot_services::thread_origin::platform_of;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_session_api::tree::tree_page;
use charliebot_store::TaskTreeSnapshot;
use charliebot_store::listener_files;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_triggers::triggers::{
  MAX_TRIGGER_DELAY_SECONDS, MAX_WATCH_WAIT_SECONDS, list_session_triggers,
  list_session_triggers_sync,
};
use serde::Deserialize;
use serde_json::Value;

use crate::audit::web_turn_checks_apply;
use crate::handoff::OPEN;
use crate::pending_wake_timing::{SLOW_CHECK, StepTimes};
use crate::status_record::{WAITING_FIELD, read_stored};

/// The check's name in the turn-end check list.
pub const PENDING_WAKE_ENTRY: &str = "pending-wake";

/// The switch that turns the direct snapshot traversal on or off.
pub const USE_DIRECT_PENDING_WAKE: &str = "USE_DIRECT_PENDING_WAKE";

/// The reason of a turn's first miss: the states a line can be in when its turn ends with the task open. The wait
/// limits come from the trigger constants, so the text follows a change to either limit. A session a chat thread
/// opened asks in its thread, so its two item lines name the thread instead of Waiting on you.
pub(crate) fn block_reason(platform: Option<&'static str>) -> String {
  let watch_days = MAX_WATCH_WAIT_SECONDS / 86_400;
  let delay_hours = MAX_TRIGGER_DELAY_SECONDS / 3_600;
  let (wait_line, stop_line) = match platform {
    Some(platform) => (
      format!(
        "post the ask in the session's {platform} thread with `charliebot {platform} reply` and wait for the \
         answer there"
      ),
      format!(
        "post in the session's {platform} thread with `charliebot {platform} reply` that the line has stopped, \
         why, and the reply that restarts it"
      ),
    ),
    None => (
      "list each one in Waiting on you".to_string(),
      "list one Waiting on you item that says the line has stopped, why, and the reply that restarts it".to_string(),
    ),
  };
  format!(
    "pending-wake check: a turn that ends with the task open leaves the line in one of these states:\n\
     - When the work can go on now, continue it in this turn or in a delegated task.\n\
     - When a job, a restart or another session is still waited on, set a trigger \
     (`charliebot session trigger --help`): a wait with `--watch` or `--cmd` accepts up to \
     {watch_days} days ({MAX_WATCH_WAIT_SECONDS}s) and the server checks unfinished targets every \
     {delay_hours} hours without waking the session while they answer; a wait without a watch stays \
     within {delay_hours} hours ({MAX_TRIGGER_DELAY_SECONDS}s).\n\
     - When a wait on the user exists, {wait_line}.\n\
     - When the work is delivered, send it with a close request.\n\
     - When the line cannot go on, {stop_line}."
  )
}

/// The block of a miss on a marked line: the line keeps working. A session a chat thread opened posts its asks in
/// its thread where a web session keeps its Waiting on you items listed.
fn marked_block_reason(platform: Option<&'static str>) -> String {
  let asks = match platform {
    Some(platform) => {
      format!(
        "Post each ask in the session's {platform} thread with `charliebot {platform} reply`."
      )
    }
    None => "Keep Waiting on you items listed until settled.".to_string(),
  };
  format!(
    "Continue with the next useful step now. A trigger set for a time still fires at that time, \
     and the time before it is for other work. When you have no ideas left, delegate a search \
     for ideas. {asks}"
  )
}

/// The notice of a miss after a block in the same turn: the turn left no wake, so the line has stopped.
const NOTICE: &str =
  "pending-wake check: this turn left no wake, so the line has stopped. A reply restarts it.";

/// The state of a tree row whose run is in progress.
pub(crate) const RUNNING: &str = "running";
/// The rows of one session-tree page that the wake search reads.
const TREE_PAGE_LIMIT: usize = 100;

/// One row of the session tree page, with the fields the wake search reads.
#[derive(Deserialize)]
struct TreeRow {
  id: String,
  task_state: String,
  work_state: String,
  has_queued_start: bool,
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
  check_pending_wake_slow_after(
    features,
    input,
    env_switch::on_unless_off(USE_DIRECT_PENDING_WAKE),
    SLOW_CHECK,
  )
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
  let store = features.clone();
  let session = input.session_id.clone();
  let (marked, finished) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
    let mut finished = false;
    let mut prompts = Vec::new();
    let marked = check_line(
      |id| store.store.session_dir(id),
      &session,
      |meta| {
        if meta.id == session {
          finished = crate::reply::is_manager_session(&meta)
            && meta
              .extra
              .get(WEB_STATUS)
              .and_then(|s| s.get(crate::status_record::REMAINING_FIELD))
              .and_then(Value::as_array)
              .is_some_and(Vec::is_empty);
        } else if finished && meta.subtree_prompt_ref.is_some() {
          prompts.push(meta);
        }
      },
    )?;
    if !marked {
      for parent in prompts {
        if store.store.project_brief(&parent)? {
          return Ok((false, true));
        }
      }
    }
    Ok((marked, false))
  })
  .await??;
  if finished {
    return Ok(CheckResult::Pass);
  }
  if marked && (input.exit_code != 0 || input.continuation_failed) {
    return Ok(CheckResult::Pass);
  }
  let wake = if direct {
    wake_found_blocking(features, input, marked, Arc::clone(&steps)).await
  } else {
    wake_found(features, input, marked, &steps).await
  };
  steps.log_if_slow(&input.session_id, started.elapsed(), slow_after);
  if wake? {
    return Ok(CheckResult::Pass);
  }
  if marked {
    if blocked_before(&input.turn) {
      features.hooks.arm_idle()?(input.session_id.clone()).await?;
      return Ok(CheckResult::Pass);
    }
    return Ok(CheckResult::Block(marked_block_reason(thread_platform(
      features,
      &input.session_id,
    )?)));
  }
  if blocked_before(&input.turn) {
    return Ok(CheckResult::Notice(NOTICE.to_string()));
  }
  Ok(CheckResult::Block(block_reason(thread_platform(features, &input.session_id)?)))
}

/// Whether `session` is marked: it or a session above it holds `keep_improving`. `session_dir` names the directory
/// of a session id.
pub fn covered(session_dir: impl Fn(&str) -> PathBuf, session: &str) -> anyhow::Result<bool> {
  check_line(session_dir, session, |_| {})
}

fn check_line(
  session_dir: impl Fn(&str) -> PathBuf,
  session: &str,
  visit: impl FnMut(SessionMetadata),
) -> anyhow::Result<bool> {
  line_marked(session_dir, session, crate::status_record::KEEP_IMPROVING, visit)
}

/// Whether the idle check wakes `session`: the mark covers it, its task is open, no run is in
/// progress or queued to start or has started since `created`, and it holds no wake by the
/// marked-line rules.
pub(crate) fn idle_due(
  features: &Arc<FeatureContext>,
  session: &str,
  created: UtcDateTime,
) -> anyhow::Result<bool> {
  let store = &features.store;
  if !covered(|id| store.session_dir(id), session)?
    || store.task_state_fast(session)? != OPEN
    || store.task_tree_activity(session)?.is_active()
    || store
      .list_run_records_sync(session)?
      .iter()
      .any(|run| run.started_at.is_some_and(|start| start > created))
  {
    return Ok(false);
  }
  Ok(!wake_found_direct(features, session, &Value::Null, true, &StepTimes::default())?)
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
  marked: bool,
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  if !marked && steps.timed("status", || waiting_on_user(&input.status))? {
    return Ok(true);
  }
  if !marked && steps.timed("metadata", || dir_wake(features, &input.session_id))? {
    return Ok(true);
  }
  let listened =
    (!marked).then(|| steps.timed("listeners", || listening_sessions(features))).transpose()?;
  if listened.as_ref().is_some_and(|ids| ids.contains(&input.session_id)) {
    return Ok(true);
  }
  let (scheduled, held) =
    steps.timed("bound_next_fire", || bound_fire_of(features, &input.session_id))?;
  if held
    || steps
      .timed_async("pending_triggers", trigger_holds_wake(features, &input.session_id, marked))
      .await?
  {
    return Ok(true);
  }
  let held_runs = steps.timed("held_runs", || features.hooks.held_runs()?.held_run_reasons())?;
  let session = &input.session_id;
  subtree_holds_wake(features, session, marked, &scheduled, listened.as_ref(), &held_runs, steps)
    .await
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
  marked: bool,
  steps: Arc<StepTimes>,
) -> anyhow::Result<bool> {
  let features = Arc::clone(features);
  let session_id = input.session_id.clone();
  let status = input.status.clone();
  let queued = Instant::now();
  tokio::task::spawn_blocking(move || {
    steps.record_since("blocking_pool_wait", queued);
    wake_found_direct(&features, &session_id, &status, marked, &steps)
  })
  .await
  .context("join the pending-wake read")?
}

/// Whether the session or an open descendant holds a wake, read from one task-tree snapshot and no tree-page rows.
fn wake_found_direct(
  features: &Arc<FeatureContext>,
  session_id: &str,
  status: &Value,
  marked: bool,
  steps: &StepTimes,
) -> anyhow::Result<bool> {
  if !marked && steps.timed("status", || waiting_on_user(status))? {
    return Ok(true);
  }
  if !marked && steps.timed("metadata", || dir_wake(features, session_id))? {
    return Ok(true);
  }
  let listened =
    (!marked).then(|| steps.timed("listeners", || listening_sessions(features))).transpose()?;
  if listened.as_ref().is_some_and(|ids| ids.contains(session_id)) {
    return Ok(true);
  }
  let (scheduled, held) = steps.timed("bound_next_fire", || bound_fire_of(features, session_id))?;
  if held
    || steps.timed("pending_triggers", || trigger_holds_wake_sync(features, session_id, marked))?
  {
    return Ok(true);
  }
  let snapshot = steps.timed("tree_snapshot", || features.store.task_tree_snapshot())?;
  let listened = listened.as_ref();
  subtree_holds_wake_direct(features, &snapshot, session_id, marked, &scheduled, listened, steps)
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

fn user_wake(
  features: &FeatureContext,
  id: &str,
  listeners: Option<&HashSet<String>>,
) -> anyhow::Result<bool> {
  let Some(ids) = listeners else { return Ok(false) };
  Ok(ids.contains(id) || dir_wake(features, id)?)
}

pub(crate) fn session_metadata(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<SessionMetadata> {
  features
    .store
    .read_metadata_fresh(session_id)
    .map_err(|error| anyhow::anyhow!("read the metadata of session {session_id}: {error:?}"))?
    .with_context(|| format!("session {session_id} has no metadata"))
}

/// Whether a session's metadata holds a wake: a non-empty Waiting on you list. The stored record's decode counts a
/// session a chat thread opened's items as none. A status it cannot read holds no wake, and the read's failure is
/// logged.
fn dir_wake(features: &FeatureContext, session_id: &str) -> anyhow::Result<bool> {
  let meta = session_metadata(features, session_id)?;
  match read_stored(&meta) {
    Ok(status) => Ok(status.is_some_and(|status| !status.waiting.is_empty())),
    Err(error) => {
      tracing::warn!(session_id, error = %format!("{error:#}"), "pending_wake_status_unreadable");
      Ok(false)
    }
  }
}

/// The platform of the chat thread that opened `session_id`, or `None` for a session bound to no thread.
fn thread_platform(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Option<&'static str>> {
  Ok(platform_of(&session_metadata(features, session_id)?))
}

/// Whether a session's triggers hold a wake: a pending one does, except that on a marked line a pending one with no
/// watch target only waits for a time and holds none.
fn any_holds_wake(triggers: &[PendingTrigger], marked: bool) -> bool {
  triggers.iter().any(|trigger| {
    trigger.status == TriggerStatus::Pending && (!marked || !trigger.watch_targets.is_empty())
  })
}

/// Whether a session's delayed triggers hold a wake.
async fn trigger_holds_wake(
  features: &FeatureContext,
  session_id: &str,
  marked: bool,
) -> anyhow::Result<bool> {
  Ok(any_holds_wake(&list_session_triggers(features, session_id).await?, marked))
}

/// [`trigger_holds_wake`], read through the trigger list's blocking form.
pub(crate) fn trigger_holds_wake_sync(
  features: &FeatureContext,
  session_id: &str,
  marked: bool,
) -> anyhow::Result<bool> {
  Ok(any_holds_wake(&list_session_triggers_sync(features, session_id)?, marked))
}

/// Whether an open child of `parent_id` holds a wake, matching the inclusion rule of
/// `tree_page(include_archived=false)` without computing the page's rows. An archived parent keeps an open child only
/// while active work lives below that child; an unarchived parent keeps every open child without scanning below it.
fn subtree_holds_wake_direct(
  features: &Arc<FeatureContext>,
  snapshot: &TaskTreeSnapshot,
  parent_id: &str,
  marked: bool,
  scheduled: &HashSet<String>,
  listened: Option<&HashSet<String>>,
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
      if features.store.task_tree_activity(child_id)?.is_active() {
        return Ok(None);
      }
      if !parent_archived || snapshot.has_active_descendant(&features.store, child_id)? {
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
      if scheduled.contains(child_id) || user_wake(features, child_id, listened)? {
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
      if trigger_holds_wake_sync(features, child_id, marked)? {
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
      && subtree_holds_wake_direct(
        features, snapshot, child_id, marked, scheduled, listened, steps,
      )?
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
  marked: bool,
  scheduled: &HashSet<String>,
  listened: Option<&HashSet<String>>,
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
      if row.work_state == RUNNING || row.has_queued_start {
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
    if scheduled.contains(&row.id) || user_wake(features, &row.id, listened)? {
      return Ok(true);
    }
  }
  for row in &open {
    if trigger_holds_wake(features, &row.id, marked).await? {
      return Ok(true);
    }
  }
  for row in &open {
    if row.open_descendant_count > 0
      && Box::pin(subtree_holds_wake(features, &row.id, marked, scheduled, listened, held, steps))
        .await?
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
#[path = "pending_wake_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "pending_wake_listener_tests.rs"]
mod listener_tests;

#[cfg(test)]
#[path = "pending_wake_above_tests.rs"]
mod above_tests;
