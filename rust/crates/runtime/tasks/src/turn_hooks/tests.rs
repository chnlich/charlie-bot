use charliebot_core::event_types::{ERROR, FROM_SESSION, SCHEDULED_TRIGGER, USER};
use std::path::Path;

use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::ChatEvent;
use futures_util::future::BoxFuture;

use super::*;
use crate::task_runtime::TaskRuntime;

fn input(turn: Vec<Value>) -> TurnInput {
  TurnInput {
    session_id: "synthetic-session".to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn,
  }
}

/// A `turn_hooks` record, with the given results, named `id`.
fn record(id: &str, results: Value) -> Value {
  json!({"type": TURN_HOOKS, "id": id, "results": results})
}

fn block_result(name: &str, reason: &str) -> Value {
  json!({"name": name, "result": "block", "reason": reason})
}

/// The check list that names `names` in order.
fn hooks(names: &[&str]) -> String {
  serde_json::to_string(names).unwrap()
}

/// The names the test contribution answers. Each answers from the turn's events, as the web checks do.
const TEST_CHECKS: [&str; 9] = [
  "pass-after-continuation",
  "always-blocks",
  "always-blocks-two",
  "web-status",
  "notice-after-failed-continuation",
  "notice-after-continuation",
  "fails",
  "hangs",
  "refuses-the-run",
];

/// The event that `AttachingTurns` persists for each notice it attaches.
const ATTACHED_NOTICE: &str = "test_attached_notice";

/// The test checks' answers. A block carries the reason `needs work`.
async fn answer(name: &str, input: &TurnInput) -> anyhow::Result<CheckResult> {
  let block = CheckResult::Block("needs work".to_string());
  let continued = input.turn.iter().any(|event| event["type"] == "continuation_ran");
  match name {
    // Blocks until the turn holds a continuation's event, then passes.
    "pass-after-continuation" => Ok(if continued { CheckResult::Pass } else { block }),
    "always-blocks" | "always-blocks-two" | "web-status" => Ok(block),
    // Blocks, and on a failed continuation answers its second miss with a notice.
    "notice-after-failed-continuation" => Ok(if input.continuation_failed {
      CheckResult::Notice("failed continuation".to_string())
    } else {
      block
    }),
    // Blocks until the turn holds a continuation's event, then passes with a notice.
    "notice-after-continuation" => {
      Ok(if continued { CheckResult::Notice("needs a look".to_string()) } else { block })
    }
    "fails" => anyhow::bail!("the check failed"),
    "refuses-the-run" => Ok(CheckResult::Fail("the report still does not parse".to_string())),
    "hangs" => {
      tokio::time::sleep(Duration::from_secs(30)).await;
      Ok(CheckResult::Pass)
    }
    other => anyhow::bail!("no test check named {other}"),
  }
}

/// A turn contribution that owns every manager session's turn-end checks, as the web contribution does for web
/// sessions. It attaches a notice when the turn holds a user message, and has no message to attach to otherwise.
struct AttachingTurns;

impl TurnContribution for AttachingTurns {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    _meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(true)
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &TEST_CHECKS
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    _features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move { answer(name, input).await })
  }

  fn show_turn_notice<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
    turn: &'a [Value],
    _exit_code: i64,
    message: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      if !turn.iter().any(|event| event["type"] == USER) {
        return Ok(false);
      }
      features
        .store
        .persist_and_broadcast(session_id, json!({"type": ATTACHED_NOTICE, "content": message}))
        .await?;
      Ok(true)
    })
  }
}

fn register_attaching_turns(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.turn_contribution("attaching-turns", Arc::new(AttachingTurns))
}

/// A manager session in a fresh checkout at `home` whose turn-end list is `hooks`. Its turns are owned by
/// `AttachingTurns`. The task objects that the session's turns and notices reach are returned with it.
async fn checkpoint_session(
  home: &Path,
  hooks: &str,
  request_id: &str,
) -> (Arc<TaskRuntime>, SessionMetadata) {
  let features = crate::test_fixtures::features_with(
    home,
    home,
    &crate::test_fixtures::claude_config(None),
    |registry| {
      charliebot_backends::drivers::claude_code::register(registry)?;
      register_attaching_turns(registry)
    },
  );
  crate::test_fixtures::write_checkout(home);
  let tasks = crate::test_support::task_runtime_over(features);
  std::fs::write(home.join(HOOKS_FILE), hooks).unwrap();
  let meta = crate::test_fixtures::manager_session(
    &tasks.features,
    request_id,
    "fable",
    None,
    "cc-synthetic",
  )
  .await;
  (tasks, meta)
}

/// The session's pending inputs as the dispatcher reads them.
fn pending_events(tasks: &TaskRuntime, session_id: &str) -> Vec<Value> {
  let inputs: Vec<ChatEvent> = tasks.dispatch.pending_inputs(session_id).unwrap();
  inputs.into_iter().map(|event| event.to_value()).collect()
}

fn pending_ids(tasks: &TaskRuntime, session_id: &str) -> Vec<String> {
  pending_events(tasks, session_id)
    .iter()
    .map(|event| event["id"].as_str().unwrap().to_string())
    .collect()
}

async fn append(features: &FeatureContext, session_id: &str, event: Value) {
  features.store.append_chat_event(session_id, event).await.unwrap();
}

fn turn_events(features: &FeatureContext, session_id: &str) -> Vec<Value> {
  read_log(features, session_id).unwrap().turn
}

fn count_of(turn: &[Value], event_type: &str) -> usize {
  turn.iter().filter(|event| event["type"] == event_type).count()
}

#[test]
fn a_block_continues_with_each_blocked_entry_named_in_the_prompt() {
  let record = record(
    "r1",
    json!([
      {"name": "web-reply", "result": "pass"},
      block_result("web-reply", "answer the question"),
      block_result("web-status", "set the status"),
    ]),
  );
  assert_eq!(
    continuation_prompt(&record),
    "web-reply: answer the question\n\nweb-status: set the status"
  );
}

#[test]
fn failure_and_quota_finish_extras_skip_the_normal_checkpoint() {
  let mut failure = serde_json::Map::new();
  failure.insert(crate::master_run::FINISH_FAILURE_REASON.to_string(), json!("quota"));
  let mut quota = serde_json::Map::new();
  quota.insert(crate::master_run::FINISH_QUOTA_EXHAUSTED.to_string(), json!(true));
  assert!(skips_checkpoint(&failure));
  assert!(skips_checkpoint(&quota));
  assert!(!skips_checkpoint(&serde_json::Map::new()));
}

#[tokio::test]
async fn a_check_past_its_time_limit_is_an_error() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, _meta) =
    checkpoint_session(home.path(), &hooks(&["hangs"]), "turn-hooks-timeout").await;
  let features = &tasks.features;
  let contributions: Vec<Arc<dyn TurnContribution>> = vec![Arc::new(AttachingTurns)];

  let ran = run_checks(
    &["hangs".to_string()],
    &contributions,
    features,
    &input(vec![]),
    Duration::from_millis(20),
  )
  .await;

  assert!(
    matches!(&ran[0].outcome, Outcome::Error { message } if message.starts_with("timed out")),
    "{:?}",
    ran[0]
  );
  assert!(ran[0].duration_ms >= 20, "the timed-out check ran for its limit: {:?}", ran[0]);
}

#[tokio::test]
async fn a_list_name_no_contribution_answers_fails_the_checkpoint() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) =
    checkpoint_session(home.path(), &hooks(&["no-such-check"]), "turn-hooks-unknown").await;
  let features = &tasks.features;

  let error = checkpoint(features, &tasks.completion, &meta.id, "synthetic-run", &meta, 0, true)
    .await
    .unwrap_err();
  assert!(format!("{error:#}").contains("no-such-check"), "{error:#}");
}

#[test]
fn the_four_crash_states_read_from_the_log() {
  // 1. No block in the turn: the checkpoint runs the list.
  assert_eq!(pending_block(&[json!({"type": "user", "id": "u1"})]), None);

  // 2. A block recorded, nothing after it: the continuation has not run, so it resumes with the stored reason.
  let blocked = record("r1", json!([block_result("web-reply", "answer")]));
  assert_eq!(pending_block(std::slice::from_ref(&blocked)), Some(0));

  // 3. A block recorded, and its reason shown (the display is not a continuation): still resumes.
  let shown = json!({"type": AGENT_MESSAGE, "id": "m1", TURN_HOOKS_ID: "r1", "content": "answer"});
  assert_eq!(pending_block(&[blocked.clone(), shown.clone()]), Some(0));

  // 4. A block recorded, then a continuation event: the continuation ran, so nothing is pending and the checkpoint
  // runs the list again.
  let reply = json!({"type": "web_reply", "id": "w1"});
  assert_eq!(pending_block(&[blocked, shown, reply]), None);
}

#[test]
fn a_later_list_run_after_a_continuation_is_not_a_pending_block() {
  let blocked = record("r1", json!([block_result("web-reply", "answer")]));
  let passed = record("r2", json!([{"name": "web-reply", "result": "pass"}]));
  assert_eq!(pending_block(&[blocked, passed]), None);
}

#[test]
fn the_cap_counts_only_the_blocks_each_run_handed_back() {
  let handed_to = |run: &str| {
    let mut event = record("r", json!([block_result("web-reply", "answer")]));
    event[HANDED_BACK_TO] = json!(run);
    event
  };
  let turn: Vec<Value> =
    (0..MAX_CONTINUATIONS).map(|_| handed_to("run-a")).chain([handed_to("run-b")]).collect();
  assert_eq!(continued_blocks(&turn, "run-a"), MAX_CONTINUATIONS);
  assert_eq!(continued_blocks(&turn, "run-b"), 1);
  assert_eq!(continued_blocks(&turn[..0], "run-a"), 0);
}

#[test]
fn a_received_input_carries_its_receipt_time() {
  let turn = [
    json!({"type": "user", "id": "u1", "received_at": "2026-01-01T00:00:01Z"}),
    json!({"type": "user", "id": "u2"}),
  ];
  let receipts = received_receipts(&turn).unwrap();
  assert_eq!(receipts.len(), 1);
  assert_eq!(receipts[0].input_event_id, "u1");
  assert_eq!(receipts[0].at, UtcDateTime::parse("2026-01-01T00:00:01Z").unwrap());
}

#[test]
fn status_checks_read_on_unless_the_session_stores_false() {
  let mut meta = SessionMetadata::new("s", "S", charliebot_store::metadata::TaskProfile::Manager);
  assert!(status_checks_of(&meta).unwrap());
  meta.set_extra(STATUS_CHECKS, json!(false));
  assert!(!status_checks_of(&meta).unwrap());
  meta.set_extra(STATUS_CHECKS, json!("off"));
  assert!(status_checks_of(&meta).is_err());
}

#[tokio::test]
async fn a_block_replays_without_a_second_record_until_its_continuation_runs_then_passes() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) =
    checkpoint_session(home.path(), &hooks(&["pass-after-continuation"]), "turn-hooks-pass").await;
  let features = &tasks.features;
  let session_id = &meta.id;

  let first = checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
    .await
    .unwrap();
  assert_eq!(first, Checkpoint::Continue("pass-after-continuation: needs work".to_string()));

  // A restart before the continuation ran replays the same block: no second record and no second reason.
  let replayed =
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap();
  assert_eq!(replayed, first);
  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, TURN_HOOKS), 1);
  assert_eq!(count_of(&turn, AGENT_MESSAGE), 1);

  append(features, session_id, json!({"type": "continuation_ran", "id": "c1"})).await;
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, TURN_HOOKS), 2);
  assert_eq!(count_of(&turn, AGENT_MESSAGE), 1);
  let last_record = turn.iter().rev().find(|event| event["type"] == TURN_HOOKS).unwrap();
  assert_eq!(last_record["results"][0]["result"], "pass");
  assert!(
    last_record["results"][0]["duration_ms"].is_u64(),
    "each result carries its duration: {last_record}"
  );
}

#[tokio::test]
async fn a_continuation_that_errors_reaches_its_block_as_the_second_miss() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(
    home.path(),
    &hooks(&["notice-after-failed-continuation"]),
    "turn-hooks-failed",
  )
  .await;
  let features = &tasks.features;
  let session_id = &meta.id;

  let first = checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
    .await
    .unwrap();
  assert_eq!(
    first,
    Checkpoint::Continue("notice-after-failed-continuation: needs work".to_string())
  );
  append(
    features,
    session_id,
    json!({"type": "assistant_error", "id": "e1", "content": "Agent error"}),
  )
  .await;

  // The continuation exited with an error: its checkpoint judges that block's second miss, passing with the notice.
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 1, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  let last_record = turn.iter().rev().find(|event| event["type"] == TURN_HOOKS).unwrap();
  assert_eq!(last_record["results"][0]["result"], "pass");
  assert_eq!(last_record["results"][0]["system_message"], "failed continuation");
}

#[tokio::test]
async fn a_block_that_never_passes_continues_eight_times_then_the_turn_ends() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) =
    checkpoint_session(home.path(), &hooks(&["always-blocks"]), "turn-hooks-cap").await;
  let features = &tasks.features;
  let session_id = &meta.id;

  for continuation in 1..=MAX_CONTINUATIONS {
    let answer =
      checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
        .await
        .unwrap();
    assert_eq!(
      answer,
      Checkpoint::Continue("always-blocks: needs work".to_string()),
      "continuation {continuation}"
    );
    append(
      features,
      session_id,
      json!({"type": "continuation_ran", "id": format!("c{continuation}")}),
    )
    .await;
  }
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, TURN_HOOKS), MAX_CONTINUATIONS + 1);
  assert_eq!(count_of(&turn, AGENT_MESSAGE), MAX_CONTINUATIONS + 1);
}

#[tokio::test]
async fn a_failing_check_is_shown_and_ends_the_turn_without_continuing() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(home.path(), &hooks(&["fails"]), "turn-hooks-error").await;
  let features = &tasks.features;
  let session_id = &meta.id;

  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  let record = turn.iter().find(|event| event["type"] == TURN_HOOKS).unwrap();
  assert_eq!(record["results"][0]["result"], "error");
  let errors: Vec<&Value> = turn.iter().filter(|event| event["type"] == ERROR).collect();
  assert_eq!(errors.len(), 1);
  assert!(
    errors[0]["message"].as_str().unwrap().starts_with("Turn-end check fails failed: "),
    "{}",
    errors[0]
  );
}

#[tokio::test]
async fn a_refusal_fails_the_run_with_its_reason_and_hands_nothing_back() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) =
    checkpoint_session(home.path(), &hooks(&["refuses-the-run"]), "turn-hooks-refusal").await;
  let features = &tasks.features;
  let session_id = &meta.id;

  let error = checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
    .await
    .unwrap_err();
  assert!(error.to_string().contains("the report still does not parse"), "{error}");
  let turn = turn_events(features, session_id);
  let record = turn.iter().find(|event| event["type"] == TURN_HOOKS).unwrap();
  assert_eq!(record["results"][0]["result"], "fail");
  assert!(record.get(HANDED_BACK_TO).is_none(), "{record}");
  assert_eq!(count_of(&turn, ERROR), 1);
}

#[tokio::test]
async fn a_block_reason_shows_before_a_later_entry_errors_and_ends_the_turn() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(
    home.path(),
    &hooks(&["always-blocks", "fails"]),
    "turn-hooks-block-then-error",
  )
  .await;
  let features = &tasks.features;
  let session_id = &meta.id;

  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  let reason = turn
    .iter()
    .position(|event| {
      event["type"] == AGENT_MESSAGE
        && event["from_session_name"] == "always-blocks"
        && event["content"] == "needs work"
    })
    .expect("the block's reason is shown to the agent");
  let error = turn
    .iter()
    .position(|event| event["type"] == ERROR)
    .expect("the failing check's error is shown");
  assert!(reason < error, "the reason shows before the error that ends the turn");
  assert_eq!(count_of(&turn, TURN_HOOKS), 1);
}

#[tokio::test]
async fn a_block_without_a_conversation_ends_the_turn_with_a_message() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) =
    checkpoint_session(home.path(), &hooks(&["always-blocks"]), "turn-hooks-no-chat").await;
  let features = &tasks.features;
  let session_id = &meta.id;

  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, false)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, TURN_HOOKS), 1);
  assert_eq!(count_of(&turn, AGENT_MESSAGE), 1);
  assert_eq!(count_of(&turn, ERROR), 1);
}

#[tokio::test]
async fn each_block_of_a_web_session_is_shown_under_its_own_entry_name() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(
    home.path(),
    &hooks(&["always-blocks", "always-blocks-two", "web-status"]),
    "turn-hooks-sender",
  )
  .await;
  let features = &tasks.features;
  let session_id = &meta.id;

  assert!(matches!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Continue(_)
  ));
  let turn = turn_events(features, session_id);
  let senders: Vec<&str> = turn
    .iter()
    .filter(|event| event["type"] == AGENT_MESSAGE)
    .map(|event| event["from_session_name"].as_str().unwrap())
    .collect();
  assert_eq!(senders, ["always-blocks", "always-blocks-two", "web-status"]);
}

#[tokio::test]
async fn a_trigger_turn_notice_is_recorded_once_and_admits_no_input() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(
    home.path(),
    &hooks(&["notice-after-continuation"]),
    "turn-hooks-trigger-notice",
  )
  .await;
  let features = &tasks.features;
  let session_id = &meta.id;
  append(features, session_id, json!({"type": SCHEDULED_TRIGGER, "id": "t1", "content": "wake"}))
    .await;
  let pending_before = pending_ids(&tasks, session_id);

  assert!(matches!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Continue(_)
  ));
  append(features, session_id, json!({"type": "continuation_ran", "id": "c1"})).await;
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  // A restart before the turn ends replays the check: the turn already holds its notice, so none is recorded again.
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );

  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, ATTACHED_NOTICE), 0);
  let notices: Vec<&Value> =
    turn.iter().filter(|event| event["content"] == "needs a look").collect();
  assert_eq!(notices.len(), 1);
  assert_eq!(notices[0]["type"], WEB_REPLY_NOTICE);
  assert!(notices[0][WEB_REPLY_NOTICE][INPUT_EVENT_ID].is_null(), "no user message is linked");
  // The notice admits no input, so the session holds the inputs it held before, and no further turn starts.
  assert_eq!(pending_ids(&tasks, session_id), pending_before);
}

#[tokio::test]
async fn a_turn_notice_propagates_up_three_levels_without_waking_its_source() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, grandparent) =
    checkpoint_session(home.path(), &hooks(&["notice-after-continuation"]), "turn-hooks-parent")
      .await;
  tasks.dispatch.set_executor(None);
  let features = &tasks.features;
  let parent = crate::test_fixtures::child_manager_session(
    features,
    &grandparent.id,
    "turn-hooks-parent-child",
    "cc-parent",
  )
  .await;
  let child = crate::test_fixtures::child_manager_session(
    features,
    &parent.id,
    "turn-hooks-child",
    "cc-child",
  )
  .await;
  let session_id = &child.id;
  append(features, session_id, json!({"type": SCHEDULED_TRIGGER, "id": "t1", "content": "wake"}))
    .await;
  let child_pending = pending_ids(&tasks, session_id);

  assert!(matches!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &child, 0, true)
      .await
      .unwrap(),
    Checkpoint::Continue(_)
  ));
  append(features, session_id, json!({"type": "continuation_ran", "id": "c1"})).await;
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &child, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  // A restart before the turn ends replays the check: the child keeps one notice and the parent one input.
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &child, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );

  assert_eq!(
    pending_ids(&tasks, session_id),
    child_pending,
    "the child's notice starts no child turn"
  );
  let from_child: Vec<Value> = pending_events(&tasks, &parent.id)
    .into_iter()
    .filter(|event| event["type"] == AGENT_MESSAGE && event[FROM_SESSION] == child.id)
    .collect();
  assert_eq!(from_child.len(), 1, "the parent holds the notice once");
  assert!(from_child[0]["content"].as_str().unwrap().contains("needs a look"), "{}", from_child[0]);

  // Run the parent's checkpoint against the child's input; its own second miss sends one notice to its parent.
  let parent_pending = pending_ids(&tasks, &parent.id);
  assert!(matches!(
    checkpoint(features, &tasks.completion, &parent.id, "synthetic-run", &parent, 0, true)
      .await
      .unwrap(),
    Checkpoint::Continue(_)
  ));
  append(features, &parent.id, json!({"type": "continuation_ran", "id": "parent-c1"})).await;
  assert_eq!(
    checkpoint(features, &tasks.completion, &parent.id, "synthetic-run", &parent, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );
  assert_eq!(
    checkpoint(features, &tasks.completion, &parent.id, "synthetic-run", &parent, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );

  let parent_turn = turn_events(features, &parent.id);
  let parent_notices: Vec<&Value> = parent_turn
    .iter()
    .filter(|event| event["type"] == WEB_REPLY_NOTICE && event["content"] == "needs a look")
    .collect();
  assert_eq!(parent_notices.len(), 1, "the parent records its own notice once");
  assert!(
    parent_notices[0][WEB_REPLY_NOTICE][INPUT_EVENT_ID].is_null(),
    "the notice does not link an input"
  );
  assert_eq!(
    pending_ids(&tasks, &parent.id),
    parent_pending,
    "the parent's notice starts no parent turn"
  );
  assert_eq!(
    pending_ids(&tasks, session_id),
    child_pending,
    "the child's notice starts no child turn"
  );

  let from_parent: Vec<Value> = pending_events(&tasks, &grandparent.id)
    .into_iter()
    .filter(|event| event["type"] == AGENT_MESSAGE && event[FROM_SESSION] == parent.id)
    .collect();
  assert_eq!(from_parent.len(), 1, "the grandparent holds the parent's notice once");
  assert!(
    from_parent[0]["content"].as_str().unwrap().contains("needs a look"),
    "{}",
    from_parent[0]
  );
}

#[tokio::test]
async fn a_user_message_turn_notice_attaches_through_the_contribution_and_posts_none() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = checkpoint_session(
    home.path(),
    &hooks(&["notice-after-continuation"]),
    "turn-hooks-user-notice",
  )
  .await;
  let features = &tasks.features;
  let session_id = &meta.id;
  append(features, session_id, json!({"type": USER, "id": "u1", "content": "the question"})).await;

  assert!(matches!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Continue(_)
  ));
  append(features, session_id, json!({"type": "continuation_ran", "id": "c1"})).await;
  assert_eq!(
    checkpoint(features, &tasks.completion, session_id, "synthetic-run", &meta, 0, true)
      .await
      .unwrap(),
    Checkpoint::Finish
  );

  let turn = turn_events(features, session_id);
  assert_eq!(count_of(&turn, ATTACHED_NOTICE), 1);
  let attached = turn.iter().find(|event| event["type"] == ATTACHED_NOTICE).unwrap();
  assert_eq!(attached["content"], "needs a look");
  assert!(
    turn.iter().all(|event| event["content"] != "needs a look" || event["type"] == ATTACHED_NOTICE)
  );
}

/// A contribution that answers `web-status` on every manager session, as the web contribution does.
struct ManagerChecks;

impl TurnContribution for ManagerChecks {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.profile == charliebot_store::metadata::TaskProfile::Manager)
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &["web-status"]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    _name: &'a str,
    _features: &'a Arc<FeatureContext>,
    _input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async { Ok(CheckResult::Block("web".to_string())) })
  }
}

/// A contribution that answers `thread-reply` on the sessions bound to a thread, as the Slack contribution does.
struct ThreadChecks;

impl TurnContribution for ThreadChecks {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.extra("slack_origin").is_some_and(|origin| !origin.is_null()))
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &["thread-reply"]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    _name: &'a str,
    _features: &'a Arc<FeatureContext>,
    _input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async { Ok(CheckResult::Notice("thread".to_string())) })
  }
}

struct PassingThreadChecks;

impl TurnContribution for PassingThreadChecks {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.extra("slack_origin").is_some_and(|origin| !origin.is_null()))
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &["thread-reply"]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    _name: &'a str,
    _features: &'a Arc<FeatureContext>,
    _input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async { Ok(CheckResult::Pass) })
  }
}

/// Each name runs once, on the applicable contribution that names it. A bound manager has both contributions, a plain
/// manager only the web one, and a name no applicable contribution names passes.
#[tokio::test]
async fn each_check_runs_on_the_applicable_contribution_that_names_it() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, _meta) = checkpoint_session(
    home.path(),
    &hooks(&["web-status", "thread-reply", "unlisted"]),
    "turn-hooks-composable",
  )
  .await;
  let features = &tasks.features;
  let web: Arc<dyn TurnContribution> = Arc::new(ManagerChecks);
  let slack: Arc<dyn TurnContribution> = Arc::new(ThreadChecks);
  let names = ["web-status", "thread-reply", "unlisted"].map(str::to_string);

  let bound = vec![Arc::clone(&web), Arc::clone(&slack)];
  let ran = run_checks(&names, &bound, features, &input(vec![]), ENTRY_TIMEOUT).await;
  assert_eq!(ran[0].outcome, Outcome::Block { reason: "web".to_string() });
  assert_eq!(ran[1].outcome, Outcome::Pass { notice: Some("thread".to_string()) });
  assert_eq!(ran[2].outcome, Outcome::Pass { notice: None });

  let plain = vec![Arc::clone(&web)];
  let ran = run_checks(&names, &plain, features, &input(vec![]), ENTRY_TIMEOUT).await;
  assert_eq!(ran[1].outcome, Outcome::Pass { notice: None });
}

/// A session on two chat platforms has two contributions that answer `thread-reply`: the check runs on both.
#[tokio::test]
async fn a_name_two_contributions_answer_runs_on_both() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, _meta) =
    checkpoint_session(home.path(), &hooks(&["thread-reply"]), "turn-hooks-two-platforms").await;
  let features = &tasks.features;
  let names = ["thread-reply".to_string()];

  let both: Vec<Arc<dyn TurnContribution>> =
    vec![Arc::new(PassingThreadChecks), Arc::new(ThreadChecks)];
  let ran = run_checks(&names, &both, features, &input(vec![]), ENTRY_TIMEOUT).await;

  assert_eq!(ran.len(), 1);
  assert_eq!(ran[0].outcome, Outcome::Pass { notice: Some("thread".to_string()) });
  assert_eq!(
    merged(
      Outcome::Block { reason: "one".to_string() },
      Outcome::Block { reason: "two".to_string() }
    ),
    Outcome::Block { reason: "one\n\ntwo".to_string() }
  );
}

/// A notice goes to the contributions that name its check, never to another applicable one.
#[test]
fn a_notice_routes_to_the_contribution_that_names_its_check() {
  let web: Arc<dyn TurnContribution> = Arc::new(ManagerChecks);
  let slack: Arc<dyn TurnContribution> = Arc::new(ThreadChecks);
  let bound = vec![Arc::clone(&web), Arc::clone(&slack)];

  for (name, expected) in [("web-status", &web), ("thread-reply", &slack)] {
    let found: Vec<_> = answerers(&bound, name).collect();
    assert_eq!(found.len(), 1);
    assert!(Arc::ptr_eq(found[0], expected));
  }
  assert!(answerers(&bound, "unlisted").next().is_none());
}

/// The turn input's status counts a session a chat thread opened's Waiting on you items as none, as the stored
/// record's decode does; a session bound to no thread keeps them.
#[test]
fn a_thread_session_turn_input_counts_its_waiting_items_as_none() {
  charliebot_services::thread_origin::register_origin_field("discord", "discord_origin");
  let mut thread = SessionMetadata::new("s", "s", TaskProfile::Manager);
  thread.extra.insert("discord_origin".to_string(), json!({"thread_id": "T000"}));
  let plain = SessionMetadata::new("p", "p", TaskProfile::Manager);
  let status = json!({"now": "Running", "waiting": [{"text": "Approve"}]});

  let masked = turn_status(&thread, &status);
  assert_eq!(masked["waiting"], json!([]));
  assert_eq!(masked["now"], json!("Running"));
  assert_eq!(turn_status(&plain, &status)["waiting"], json!([{"text": "Approve"}]));
}
