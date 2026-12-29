//! The Auto session's mid-turn failover: a member that runs out of quota during a manager turn continues the turn
//! on the next member, as a retry run that carries the switch note.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::{DEFAULT_COOLDOWN, LedgerEntry};
use charliebot_core::config::{
  BackendOption, CharlieBotConfig, PoolBilling, PoolConfig, PoolMember, PoolRule,
};
use charliebot_core::event_types;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, QuotaWindowReading, option_bucket,
};
use charliebot_services::backend::Env;
use charliebot_services::{HookError, RuntimeHooks};

type PackageRegistration = (&'static str, fn(&mut RuntimeHooks) -> Result<(), HookError>);
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::LAUNCH_TEXT_FILENAME;
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind};
use charliebot_store::session_fork::HISTORY_LOCATION_NOTE;
use charliebot_store::{CreateTask, RunRecord, TaskCaller};
use charliebot_tasks::handoff;
use charliebot_tasks::master_queue::PersistAndBroadcastFn;
use charliebot_tasks::master_run::{
  FINISH_ERROR_MESSAGE, FINISH_FAILURE_REASON, FINISH_QUOTA_EXHAUSTED,
};
use charliebot_tasks::prompts::HANDOFF_NOTE_FILENAME;
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_TYPE, Scripts, Stack, script_option, settle_until, synthetic_run,
};
use serde_json::{Map, Value, json};

const MEMBER_A: &str = "member-a";
const MEMBER_B: &str = "member-b";
/// The error text aigw returns when the key's budget is spent.
const QUOTA_ERROR: &str = "API Error: 402 Insufficient Balance";

/// The id of the priority pool that the Auto sessions of these tests run on.
const AUTO_POOL_ID: &str = "auto";

/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// A scripted option billed as a subscription, the billing the Auto pool's members have.
fn subscription(id: &str, script: &str) -> BackendOption {
  BackendOption { billing: Some(PoolBilling::Subscription), ..script_option(id, script) }
}

fn auto_set() -> PoolConfig {
  PoolConfig {
    fallback: Vec::new(),
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    rule: PoolRule::Priority,
    members: vec![
      PoolMember { backend: MEMBER_A.to_string() },
      PoolMember { backend: MEMBER_B.to_string() },
    ],
    visible: true,
  }
}

/// One scripted process that prints `events` and exits with `exit_code`.
fn scripted_process(events: &[Value], exit_code: i32) -> String {
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  format!("cat <<'CB_EVENTS'\n{lines}\nCB_EVENTS\nexit {exit_code}\n")
}

/// The tool calls a member makes before its quota runs out.
fn quota_events() -> Vec<Value> {
  vec![
    json!({"type":"assistant","message":{"content":[
      {"type":"text","text":"I read the entry point."},
      {"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/synthetic/src/main.rs"}}
    ]}}),
    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"fn main() {}"}]}}),
    json!({"type":"assistant","message":{"content":[
      {"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"cargo test -p cron"}}
    ]}}),
  ]
}

fn quota_error_result() -> Value {
  json!({"type":"result","subtype":"error","is_error":true,"result":QUOTA_ERROR})
}

/// The model-access refusal the fifth review run of the cron-dropdown task ended on.
const ACCESS_REFUSED: &str = "Failed to authenticate. API Error: 401 Not allowed to access model due to tags \
                               configuration. Passed model=deepseek-flash and tags=['deepseek']";

fn access_refused_result() -> Value {
  json!({"type":"result","subtype":"error","is_error":true,"api_error_status":401,"result":ACCESS_REFUSED})
}

fn success_script() -> String {
  scripted_process(
    &[
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"Continued on the next member."}]}}),
      json!({"type":"result","subtype":"success","result":"continued"}),
    ],
    0,
  )
}

async fn auto_stack(script_a: &str, script_b: &str) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_auto(
    vec![subscription(MEMBER_A, script_a), subscription(MEMBER_B, script_b)],
    Vec::new(),
    auto_set(),
  )
  .await?;
  stack.write_access_key()?;
  Ok(stack)
}

async fn auto_session(stack: &Stack, request_id: &str) -> anyhow::Result<SessionMetadata> {
  auto_session_under(stack, request_id, None).await
}

async fn auto_session_under(
  stack: &Stack,
  request_id: &str,
  parent_id: Option<&str>,
) -> anyhow::Result<SessionMetadata> {
  Ok(
    stack
      .store()
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent_id.map(str::to_string),
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Auto session".to_string()),
          backend: Some(AUTO_POOL_ID.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?,
  )
}

fn quota_failovers(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_events(session_id)?
      .iter()
      .map(|event| event.to_value())
      .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
      .collect(),
  )
}

/// Wait until every registered run has a terminal fact.
async fn settle(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let events = stack.run_events(session_id)?;
    let runs = stack.run_records(session_id)?;
    let open = runs
      .iter()
      .map(|run| run_records::terminal_outcome(&events, &run.id))
      .collect::<charliebot_store::StoreResult<Vec<_>>>()?
      .into_iter()
      .any(|outcome| outcome.is_none());
    if !open && !runs.is_empty() {
      return Ok(runs);
    }
    anyhow::ensure!(Instant::now() < deadline, "the session's runs did not settle");
    // A run settles in tens of milliseconds, and the 0.15 s unit-test budget counts this sleep's
    // full length.
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

/// Wait until the turn's retry run has launched: both runs are registered and the retry's launch text is on disk.
///
/// The launch text is the last fact the caller asserts, so this wait ends when the retry starts rather than when
/// it finishes.
async fn wait_for_retry_launch(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let runs = stack.run_records(session_id)?;
    if let Some(retry) = runs.iter().find(|run| run.retry_of_run_id.is_some()) {
      let launch_text = stack.store().run_dir(session_id, &retry.id).join(LAUNCH_TEXT_FILENAME);
      if launch_text.is_file() {
        return Ok(runs);
      }
    }
    anyhow::ensure!(Instant::now() < deadline, "the turn's retry run did not launch");
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

/// Dispatch one turn on the session and return the run it registered.
async fn dispatch_turn(stack: &Stack, session_id: &str) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(session_id, event_types::USER, "fix the failing test", "user", json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(session_id).await?;
  Ok(
    decision["run_id"]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the dispatch names no run: {decision}"))?
      .to_string(),
  )
}

fn retry_of<'a>(runs: &'a [RunRecord], original: &RunRecord) -> &'a RunRecord {
  runs
    .iter()
    .find(|run| run.retry_of_run_id.as_deref() == Some(original.id.as_str()))
    .expect("the retry run")
}

fn original_run(runs: &[RunRecord]) -> &RunRecord {
  runs.iter().find(|run| run.retry_of_run_id.is_none()).expect("the turn's first run")
}

/// Tests ①, ② and ⑥: a 402 mid-turn continues on the next member with one switch record, and the retry's input
/// carries the absolute context paths and the four-part summary even though the session has no native id.
#[tokio::test]
#[ignore = "integration"]
async fn a_quota_end_continues_the_turn_on_the_next_member_with_the_switch_note()
-> anyhow::Result<()> {
  let mut failing = quota_events();
  failing.push(quota_error_result());
  let stack = auto_stack(&scripted_process(&failing, 1), &success_script()).await?;
  let session = auto_session(&stack, "auto-failover").await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = wait_for_retry_launch(&stack, &session.id).await?;

  assert_eq!(runs.len(), 2, "the turn continued as one retry run: {runs:?}");
  let original = original_run(&runs);
  let retry = retry_of(&runs, original);
  assert_eq!(original.backend.as_deref(), Some(MEMBER_A));
  assert_eq!(retry.backend.as_deref(), Some(MEMBER_B));
  assert_eq!(retry.kind, RunKind::ManagerTurn);
  assert_eq!(retry.input_event_ids, original.input_event_ids, "the retry reuses the turn's input");
  assert!(!retry.input_event_ids.is_empty());

  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "the chat holds one switch record: {switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["to"], MEMBER_B);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(switches[0]["set"], AUTO_POOL_ID);
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);

  let pool = Arc::clone(&stack.pool);
  let remaining = cooled_until(&pool, MEMBER_A)?.expect("the spent member is recorded out")
    - UtcDateTime::now().into_inner();
  assert!(remaining > time::Duration::minutes(29) && remaining <= DEFAULT_COOLDOWN);

  let stored = stack.store().read_metadata_fresh(&session.id)?.expect("the session is recorded");
  assert_eq!(
    stored.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!(MEMBER_B))
  );

  // The retry's input names the session chat log, the archives and the failed run's directory as absolute paths, and
  // the four summary parts. The session has no native id, so the switch note is the only context it carries.
  let prompt = std::fs::read_to_string(
    stack.store().run_dir(&session.id, &retry.id).join(LAUNCH_TEXT_FILENAME),
  )?;
  let session_dir = stack.store().session_dir(&session.id);
  let chat_log = charliebot_store::layout::chat_events_path(&session_dir);
  let archives = charliebot_store::layout::archives_dir(&session_dir);
  let failed_run_dir = stack.store().run_dir(&session.id, &original.id);
  assert!(chat_log.is_absolute() && archives.is_absolute() && failed_run_dir.is_absolute());
  assert!(prompt.contains(&chat_log.display().to_string()), "{prompt}");
  assert!(prompt.contains(&archives.display().to_string()), "{prompt}");
  assert!(prompt.contains(&failed_run_dir.display().to_string()), "{prompt}");
  assert!(
    prompt.contains(&format!("the failed run's directory at {}", failed_run_dir.display())),
    "{prompt}"
  );
  assert!(prompt.contains("pool 'auto' switched from member-a to member-b"), "{prompt}");
  // A manager's retry carries the manager note: the orientation order and the sort. Its Goals sit in its prompt.
  assert!(
    prompt.contains(
      "get oriented from your session status, then your child tasks, then the last two turns"
    ),
    "{prompt}"
  );
  assert!(
    prompt.contains(&format!("Run `charliebot session tree --root {}`", session.id)),
    "{prompt}"
  );
  assert!(prompt.contains("Then sort the parts of your task"), "{prompt}");
  assert!(prompt.contains("Handoff summary:"), "{prompt}");
  assert!(prompt.contains("done (1):"), "{prompt}");
  assert!(prompt.contains("- $ Read "), "{prompt}");
  assert!(prompt.contains("in progress: $ Bash cargo test -p cron (no result yet)"), "{prompt}");
  assert!(prompt.contains("files: /synthetic/src/main.rs"), "{prompt}");
  Ok(())
}

/// Two members that differ only in their credential hold one conversation: the retry resumes it, and its input is the
/// turn's own input with no handoff summary and no reset note.
#[tokio::test]
#[ignore = "integration"]
async fn a_spent_budget_moves_to_the_other_credential_with_the_conversation_intact()
-> anyhow::Result<()> {
  const NATIVE_ID: &str = "synthetic-native-session";
  let init = json!({"type":"system","subtype":"init","session_id":NATIVE_ID});
  let spent = json!({"type":"result","subtype":"error","is_error":true,"result":
    "API Error: Request rejected (429) · ExceededBudget: User=synthetic over budget. Spend=100.0275, Budget=100.0"});
  let scripts = Scripts::new(vec![
    scripted_process(&[init.clone(), spent], 1),
    scripted_process(&[init, json!({"type":"result","subtype":"success","result":"continued"})], 0),
  ]);
  let member = |id: &str, credential: &str| {
    let mut option = scripts.option(id, BACKEND_TYPE);
    option.model = "synthetic-model".to_string();
    option.billing = Some(PoolBilling::Subscription);
    option.type_fields.insert("credential".into(), credential.into());
    option
  };
  let stack = Stack::start_with_auto(
    vec![member(MEMBER_A, "synthetic-key-a"), member(MEMBER_B, "synthetic-key-b")],
    Vec::new(),
    auto_set(),
  )
  .await?;
  stack.write_access_key()?;
  let session = auto_session(&stack, "auto-credential-failover").await?;
  dispatch_turn(&stack, &session.id).await?;
  wait_for_retry_launch(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(runs.len(), 2, "the turn continued as one retry run: {runs:?}");
  let retry = retry_of(&runs, original_run(&runs));
  assert_eq!(retry.backend.as_deref(), Some(MEMBER_B));
  assert_eq!(quota_failovers(&stack, &session.id)?.len(), 1, "the chat records the switch");
  let builds = scripts.builds();
  assert_eq!(builds.len(), 2);
  assert_eq!(builds[1].launch.extra_flags, ["--resume", NATIVE_ID]);
  let prompt = std::fs::read_to_string(
    stack.store().run_dir(&session.id, &retry.id).join(LAUNCH_TEXT_FILENAME),
  )?;
  assert!(!prompt.contains("Handoff summary") && !prompt.contains("Context reset"), "{prompt}");
  assert!(prompt.contains("fix the failing test"), "{prompt}");
  let stored = stack.store().read_metadata_fresh(&session.id)?.expect("the session is recorded");
  assert_eq!(stored.native_backend.as_deref(), Some(MEMBER_B));
  assert_eq!(stored.cc_session_id.as_deref(), Some(NATIVE_ID));
  Ok(())
}

/// A session on the second credential stays there while the first is out, then returns to it at a turn start and
/// resumes the same conversation.
#[tokio::test]
#[ignore = "integration"]
async fn a_reset_first_credential_takes_the_session_back_with_its_conversation()
-> anyhow::Result<()> {
  const NATIVE_ID: &str = "synthetic-native-session";
  let init = json!({"type":"system","subtype":"init","session_id":NATIVE_ID});
  let done = json!({"type":"result","subtype":"success","result":"done"});
  let script = scripted_process(&[init, done], 0);
  let scripts = Scripts::new(vec![script.clone(), script.clone(), script]);
  let member = |id: &str, credential: &str| {
    let mut option = scripts.option(id, BACKEND_TYPE);
    option.model = "synthetic-model".to_string();
    option.billing = Some(PoolBilling::Payg);
    option.type_fields.insert("credential".into(), credential.into());
    option
  };
  let stack =
    turn_start_stack(member(MEMBER_A, "synthetic-key-a"), member(MEMBER_B, "synthetic-key-b"))
      .await?;
  let session = auto_session(&stack, "auto-credential-return").await?;
  record_out(&stack, MEMBER_A, None)?;
  let mut turns = Vec::new();
  for turn in 0..3 {
    if turn == 2 {
      clear_out(&stack, MEMBER_A)?;
    }
    turns.push(dispatch_turn(&stack, &session.id).await?);
    settle(&stack, &session.id).await?;
  }
  let runs = settle(&stack, &session.id).await?;

  let members: Vec<_> =
    turns.iter().map(|id| run_with_id(&runs, id).backend.as_deref().unwrap_or_default()).collect();
  assert_eq!(members, [MEMBER_B, MEMBER_B, MEMBER_A]);
  assert_eq!(scripts.builds()[2].launch.extra_flags, ["--resume", NATIVE_ID]);
  let prompt = launch_text(&stack, &session.id, &turns[2])?;
  assert!(!prompt.contains("Handoff summary") && !prompt.contains("Context reset"), "{prompt}");
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_EARLIER_MEMBER_AVAILABLE);
  Ok(())
}

/// Test ②'s failed assembly: the note still carries the paths, and the note and the switch record both say the
/// summary is unavailable with its reason.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_summary_keeps_the_paths_and_reports_the_reason() -> anyhow::Result<()> {
  let gate = tempfile::tempdir()?;
  let release_path = gate.path().join("release");
  let lines = quota_events().iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  // The hold's poll step bounds how late the script sees the release file, and the 0.15 s unit-test
  // budget counts it.
  let failing = format!(
    "cat <<'CB_EVENTS'\n{lines}\nCB_EVENTS\nwhile [ ! -e '{}' ]; do /bin/sleep 0.002; done\n\
     printf '%s\\n' '{}'\nexit 1\n",
    release_path.display(),
    quota_error_result()
  );
  let stack = auto_stack(&failing, &success_script()).await?;
  let session = auto_session(&stack, "auto-summary-unavailable").await?;
  dispatch_turn(&stack, &session.id).await?;
  // The first run holds before its error result, so the test knows its id and can break its summary assembly.
  let original = wait_for_run(&stack, &session.id).await?;
  handoff::force_summary_failure_for_test(&original.id, "synthetic assembly failure");
  std::fs::write(&release_path, "release")?;
  let runs = wait_for_retry_launch(&stack, &session.id).await?;
  handoff::clear_summary_failure_for_test(&original.id);

  let retry = retry_of(&runs, &original);
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1);
  assert_eq!(switches[0]["summary"], "unavailable: synthetic assembly failure");

  let prompt = std::fs::read_to_string(
    stack.store().run_dir(&session.id, &retry.id).join(LAUNCH_TEXT_FILENAME),
  )?;
  let session_dir = stack.store().session_dir(&session.id);
  assert!(
    prompt
      .contains(&charliebot_store::layout::chat_events_path(&session_dir).display().to_string()),
    "{prompt}"
  );
  assert!(
    prompt.contains(&stack.store().run_dir(&session.id, &original.id).display().to_string()),
    "{prompt}"
  );
  assert!(
    prompt.contains("Handoff summary unavailable: synthetic assembly failure"),
    "the note states the same reason as the switch record: {prompt}"
  );
  Ok(())
}

/// A refusal mid-turn continues on the next member the way a quota end does, records the member with the refusal
/// reason, and hands the retry a note that names the refusal.
#[tokio::test]
#[ignore = "integration"]
async fn an_access_refused_turn_continues_on_the_next_member_with_the_refusal_reason()
-> anyhow::Result<()> {
  let mut failing = quota_events();
  failing.push(access_refused_result());
  let stack = auto_stack(&scripted_process(&failing, 1), &success_script()).await?;
  let session = auto_session(&stack, "auto-access-refused").await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = wait_for_retry_launch(&stack, &session.id).await?;

  assert_eq!(runs.len(), 2, "the turn continued as one retry run: {runs:?}");
  let original = original_run(&runs);
  let retry = retry_of(&runs, original);
  assert_eq!(retry.backend.as_deref(), Some(MEMBER_B));

  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["to"], MEMBER_B);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_ACCESS_REFUSED);

  let pool = Arc::clone(&stack.pool);
  let row = bucket(&pool, MEMBER_A)?.expect("the refused member is recorded out");
  assert_eq!(row.reason.event_reason(), event_types::QUOTA_REASON_ACCESS_REFUSED);
  let remaining = row.out_until.into_inner() - UtcDateTime::now().into_inner();
  assert!(remaining > time::Duration::minutes(29) && remaining <= DEFAULT_COOLDOWN);

  let prompt = std::fs::read_to_string(
    stack.store().run_dir(&session.id, &retry.id).join(LAUNCH_TEXT_FILENAME),
  )?;
  assert!(prompt.contains("pool 'auto' switched from member-a to member-b"), "{prompt}");
  assert!(prompt.contains("the member refused access"), "{prompt}");
  assert!(!prompt.contains("the member's quota is spent"), "{prompt}");
  Ok(())
}

/// Record both auto members out until the far-future reset, so the auto pool selects none.
fn put_every_member_out(stack: &Stack) -> anyhow::Result<()> {
  let reset = UtcDateTime::parse("2999-01-02T03:04:05Z")?;
  record_out(stack, MEMBER_A, Some(reset))?;
  record_out(stack, MEMBER_B, Some(reset))
}

/// E1: a child manager whose pool has every member out at turn start keeps its input pending for the recovery, so no
/// run starts and its parent hears nothing.
#[tokio::test]
#[ignore = "integration"]
async fn an_exhausted_child_manager_turn_waits_and_notifies_no_one() -> anyhow::Result<()> {
  let stack = auto_stack(&success_script(), &success_script()).await?;
  let parent = auto_session(&stack, "auto-parent").await?;
  let child = auto_session_under(&stack, "auto-child", Some(&parent.id)).await?;
  put_every_member_out(&stack)?;
  stack
    .dispatch
    .admit_input(&child.id, event_types::USER, "fix the failing test", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(&child.id).await?;

  assert!(stack.run_records(&child.id)?.is_empty(), "no member runs");
  assert_eq!(stack.dispatch.pending_inputs(&child.id)?.len(), 1);
  let events = stack.run_event_values(&child.id)?;
  assert!(!events.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR), "{events:?}");
  let parent_events = stack.run_event_values(&parent.id)?;
  assert!(
    !parent_events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE),
    "{parent_events:?}"
  );
  Ok(())
}

/// E6: a pool with one member out still runs the turn on the other member, so the parent hears nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_turn_with_one_member_out_runs_on_the_other_and_notifies_no_one() -> anyhow::Result<()> {
  let stack = auto_stack(&success_script(), &success_script()).await?;
  let parent = auto_session(&stack, "auto-parent").await?;
  let child = auto_session_under(&stack, "auto-child", Some(&parent.id)).await?;
  record_out(&stack, MEMBER_A, Some(UtcDateTime::parse("2999-01-02T03:04:05Z")?))?;
  dispatch_turn(&stack, &child.id).await?;
  let runs = settle(&stack, &child.id).await?;

  let run = runs.last().ok_or_else(|| anyhow::anyhow!("the child ran no turn"))?;
  assert_eq!(run.backend.as_deref(), Some(MEMBER_B), "{run:?}");
  let parent_events = stack.run_event_values(&parent.id)?;
  assert!(
    !parent_events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE),
    "{parent_events:?}"
  );
  Ok(())
}

/// A member process that runs the quota test's tool calls and then ends on a spent quota.
fn spent_quota_script() -> String {
  let mut events = quota_events();
  events.push(quota_error_result());
  scripted_process(&events, 1)
}

/// G, live: a child manager's live quota end that moves to the next member sends the parent nothing. The same input
/// runs on the next member, which finishes the turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_quota_end_that_moves_to_the_next_member_notifies_no_one() -> anyhow::Result<()> {
  let stack = auto_stack(&spent_quota_script(), &success_script()).await?;
  let parent = auto_session(&stack, "auto-parent").await?;
  let child = auto_session_under(&stack, "auto-child", Some(&parent.id)).await?;
  dispatch_turn(&stack, &child.id).await?;
  wait_for_retry_launch(&stack, &child.id).await?;
  let runs = settle(&stack, &child.id).await?;

  assert_eq!(runs.len(), 2, "the turn continued as one retry run: {runs:?}");
  assert_eq!(quota_failovers(&stack, &child.id)?.len(), 1, "the chat holds one switch record");
  let parent_events = stack.run_event_values(&parent.id)?;
  assert!(
    !parent_events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE),
    "{parent_events:?}"
  );
  Ok(())
}

/// G, live: a live quota end on the last member exhausts the pool. The input waits for the recovery, and the parent
/// hears nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_quota_end_that_exhausts_the_pool_waits_and_notifies_no_one() -> anyhow::Result<()> {
  let stack = auto_stack(&spent_quota_script(), &spent_quota_script()).await?;
  let parent = auto_session(&stack, "auto-parent").await?;
  let child = auto_session_under(&stack, "auto-child", Some(&parent.id)).await?;
  dispatch_turn(&stack, &child.id).await?;
  // The first member's end moves the input to the second, whose end leaves a queued retry that waits.
  settle_until(|| Ok(stack.run_records(&child.id)?.len() == 3)).await?;

  let runs = stack.run_records(&child.id)?;
  assert_eq!(runs.iter().filter(|run| run.pid.is_none()).count(), 1, "{runs:?}");
  let parent_events = stack.run_event_values(&parent.id)?;
  assert!(
    !parent_events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE),
    "{parent_events:?}"
  );
  Ok(())
}

/// Acceptance ③'s manager half: a transient error (5xx) ends the manager turn on its member with the error; the turn
/// switches no member, records none out, and starts no retry.
#[tokio::test]
#[ignore = "integration"]
async fn a_transient_error_ends_the_turn_without_switching_members() -> anyhow::Result<()> {
  let failure = scripted_process(
    &[
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"I tried."}]}}),
      json!({"type":"result","subtype":"error","is_error":true,"result":"API Error: 500 Internal Server Error"}),
    ],
    1,
  );
  let stack = auto_stack(&failure, &success_script()).await?;
  let session = auto_session(&stack, "auto-transient").await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(runs.len(), 1, "a transient error starts no retry: {runs:?}");
  assert_eq!(runs[0].backend.as_deref(), Some(MEMBER_A), "the turn stays on its member");
  assert!(quota_failovers(&stack, &session.id)?.is_empty(), "a transient error switches no member");
  let errors = stack
    .run_events(&session.id)?
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .collect::<Vec<_>>();
  assert_eq!(errors.len(), 1, "the turn ends with one error: {errors:?}");
  let content = errors[0]["content"].as_str().expect("the error carries text");
  assert!(content.contains("500"), "the error is the run's own: {content}");
  let pool = Arc::clone(&stack.pool);
  assert!(cooled_until(&pool, MEMBER_A)?.is_none(), "a transient error records no member out");
  let stored = stack.store().read_metadata_fresh(&session.id)?.expect("the session is recorded");
  assert_eq!(
    stored.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!(MEMBER_A))
  );
  Ok(())
}

/// The loader reads the pool from `config.yaml`: the payg member is listed first, so the turn runs on the subscription
/// member only because the option's billing says so.
#[tokio::test]
#[ignore = "integration"]
async fn a_priority_pool_read_from_the_config_file_runs_on_its_subscription_member()
-> anyhow::Result<()> {
  let backends = json!({
    "options": [
      {"id": MEMBER_A, "label": "Payg", "type": BACKEND_TYPE, "model": "payg-model", "billing": "payg",
       "script": success_script()},
      {"id": MEMBER_B, "label": "Subscription", "type": BACKEND_TYPE, "model": "subscription-model",
       "billing": "subscription", "script": success_script()},
    ],
    "pools": [{"id": AUTO_POOL_ID, "label": "Auto", "rule": "priority", "members": [MEMBER_A, MEMBER_B]}],
  });
  let stack = Stack::start_with_backends_file(&backends).await?;
  stack.write_access_key()?;
  let session = auto_session(&stack, "auto-from-file").await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;
  assert_eq!(
    runs[0].backend.as_deref(),
    Some(MEMBER_B),
    "the subscription member runs the turn: {runs:?}"
  );
  Ok(())
}

/// Test ④: a quota end the live process never reports — the turn drains after a restart — switches the same way.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_quota_end_switches_like_a_live_turn() -> anyhow::Result<()> {
  let first = auto_stack("exit 0", "exit 0").await?;
  let session = auto_session(&first, "auto-drained").await?;
  first
    .store()
    .update_slot_fields(
      &session.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(
        charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
        json!(MEMBER_A),
      )]),
    )
    .await?;
  first
    .dispatch
    .admit_input(&session.id, event_types::USER, "fix the failing test", "user", json!({}))
    .await?;
  let run = {
    let guard = first.store().control_lock().await;
    let record = RunRecord {
      backend: Some(MEMBER_A.to_string()),
      model: Some(format!("{MEMBER_A}-model")),
      ..synthetic_run(&session.id, "run-drained", RunKind::ManagerTurn)
    };
    let run = first.store().register_run_locked(&guard, &session.id, record, None).await?;
    first.dispatch.claim_input_batch_locked(&guard, &session.id, &run.id, None)?;
    run
  };
  let run_dir = first.store().run_dir(&session.id, &run.id);
  std::fs::create_dir_all(&run_dir)?;
  let mut raw = quota_events();
  raw.push(quota_error_result());
  let raw_text = raw.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  std::fs::write(run_dir.join(run_records::RAW_LOG_NAME), format!("{raw_text}\n"))?;
  // The process ended unseen: the next boot drains the turn from its raw log.
  let raw_deadline = std::time::SystemTime::now() - Duration::from_secs(3600);
  std::fs::OpenOptions::new()
    .write(true)
    .open(run_dir.join(run_records::RAW_LOG_NAME))?
    .set_modified(raw_deadline)?;
  first.launch(&session.id, &run.id, 424_821, "1-424000").await?;
  let home = Arc::clone(&first.home);
  let run_id = run.id.clone();
  drop(first);

  let next = Stack::start_on_home_with_auto(
    home,
    vec![subscription(MEMBER_A, "exit 0"), subscription(MEMBER_B, &success_script())],
    Vec::new(),
    auto_set(),
  )
  .await?;
  next.write_access_key()?;
  next.boot().await?;
  let runs = settle(&next, &session.id).await?;

  let original =
    runs.iter().find(|candidate| candidate.id == run_id).expect("the drained run is recorded");
  let retry = retry_of(&runs, original);
  assert_eq!(retry.backend.as_deref(), Some(MEMBER_B));
  let switches = quota_failovers(&next, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(switches[0]["set"], AUTO_POOL_ID);
  Ok(())
}

/// Test ⑤: a refused launch that carries `quota_exhausted` is the finish recorder's signal to switch, exactly as a
/// quota error in the text is.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_launch_with_quota_exhausted_switches_the_turn() -> anyhow::Result<()> {
  let stack = auto_stack(&success_script(), &success_script()).await?;
  let session = auto_session(&stack, "auto-refused").await?;
  stack
    .store()
    .update_slot_fields(
      &session.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(
        charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
        json!(MEMBER_A),
      )]),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&session.id, event_types::USER, "fix the failing test", "user", json!({}))
    .await?;
  let run = {
    let guard = stack.store().control_lock().await;
    let record = RunRecord {
      backend: Some(MEMBER_A.to_string()),
      model: Some(format!("{MEMBER_A}-model")),
      ..synthetic_run(&session.id, "run-refused", RunKind::ManagerTurn)
    };
    let run = stack.store().register_run_locked(&guard, &session.id, record, None).await?;
    stack.dispatch.claim_input_batch_locked(&guard, &session.id, &run.id, None)?;
    run
  };
  let meta = stack.store().read_metadata_fresh(&session.id)?.expect("the session is recorded");
  let option =
    stack.cfg.get_backend_option(MEMBER_A).expect("the member is a configured option").clone();
  let raw_log = stack.store().run_dir(&session.id, &run.id).join(run_records::RAW_LOG_NAME);
  std::fs::create_dir_all(raw_log.parent().expect("the raw log has a directory"))?;
  let persist_done: PersistAndBroadcastFn = {
    let store = Arc::clone(&stack.features.store);
    Arc::new(move |session_id: String, event: Value| {
      let store = Arc::clone(&store);
      Box::pin(async move {
        store.persist_and_broadcast(&session_id, event).await?;
        Ok(())
      }) as futures_util::future::BoxFuture<'static, anyhow::Result<()>>
    })
  };
  let recorder =
    stack.adapter.manager_finish_recorder(&meta, &run.id, &option, raw_log, None, persist_done);
  let extras = Map::from_iter([
    (FINISH_QUOTA_EXHAUSTED.to_string(), json!(true)),
    (FINISH_ERROR_MESSAGE.to_string(), json!("Claude account pool has no available account")),
    (FINISH_FAILURE_REASON.to_string(), json!(event_types::QUOTA_REASON_QUOTA_ERROR)),
  ]);
  recorder(
    Some("native".to_string()),
    1,
    extras,
    json!({"type": "master_done"}),
    Some("Claude account pool has no available account".to_string()),
  )
  .await?;
  let runs = settle(&stack, &session.id).await?;

  let retry = retry_of(&runs, &run);
  assert_eq!(retry.backend.as_deref(), Some(MEMBER_B));
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1);
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);
  Ok(())
}

/// Wait for the session's first run to be registered.
async fn wait_for_run(stack: &Stack, session_id: &str) -> anyhow::Result<RunRecord> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if let Some(run) = stack.run_records(session_id)?.into_iter().next() {
      return Ok(run);
    }
    anyhow::ensure!(Instant::now() < deadline, "the session's first run did not register");
    // A run registers in tens of milliseconds, and the 0.15 s unit-test budget counts this sleep's
    // full length.
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

/// A scripted option billed as pay-as-you-go, the billing the Auto pool's fallback member has.
fn payg(id: &str, script: &str) -> BackendOption {
  BackendOption { billing: Some(PoolBilling::Payg), ..script_option(id, script) }
}

/// The tool calls of `quota_events`, then a normal finish: a turn whose handoff summary has the work it did.
fn finished_turn_script() -> String {
  let mut events = quota_events();
  events.push(json!({"type":"result","subtype":"success","result":"done"}));
  scripted_process(&events, 0)
}

/// An Auto stack whose members are `first` and `second` in that order, each with its own billing.
async fn turn_start_stack(first: BackendOption, second: BackendOption) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_auto(vec![first, second], Vec::new(), auto_set()).await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// The stack whose first member is pay-as-you-go and whose second member is a subscription. Its first turn runs on the
/// first member, and its next turn returns to the second.
async fn subscription_reset_stack() -> anyhow::Result<Stack> {
  turn_start_stack(
    payg(MEMBER_A, &finished_turn_script()),
    subscription(MEMBER_B, &success_script()),
  )
  .await
}

/// Record `member` out until `reset`, or for the default cooldown when `reset` is `None`.
fn record_out(stack: &Stack, member: &str, reset: Option<UtcDateTime>) -> anyhow::Result<()> {
  let cfg = stack.features.config.get()?;
  stack.pool.record_member_failure(
    &cfg,
    member,
    event_types::QUOTA_REASON_QUOTA_ERROR,
    QUOTA_ERROR,
    reset,
  )?;
  Ok(())
}

/// Clear `member`'s quota bucket, so the member is selectable again at once, as a re-login's recovery does.
fn clear_out(stack: &Stack, member: &str) -> anyhow::Result<()> {
  stack.pool.ledger().clear(&QuotaBucketKey::Option { option_id: member.to_string() })
}

/// Run the session's first turn on the pay-as-you-go member while the subscription member is out, then make the
/// subscription member selectable again. Return the first turn's run id.
async fn first_turn_on_payg(stack: &Stack, session_id: &str) -> anyhow::Result<String> {
  record_out(stack, MEMBER_B, None)?;
  let first = dispatch_turn(stack, session_id).await?;
  settle(stack, session_id).await?;
  clear_out(stack, MEMBER_B)?;
  Ok(first)
}

/// Wait until the run's launch text is on disk, which the launch writes before its process starts.
async fn wait_for_launch(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if stack.store().run_dir(session_id, run_id).join(LAUNCH_TEXT_FILENAME).is_file() {
      return Ok(());
    }
    anyhow::ensure!(Instant::now() < deadline, "the run {run_id} did not launch");
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

fn launch_text(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<String> {
  Ok(std::fs::read_to_string(stack.store().run_dir(session_id, run_id).join(LAUNCH_TEXT_FILENAME))?)
}

fn run_with_id<'a>(runs: &'a [RunRecord], run_id: &str) -> &'a RunRecord {
  runs.iter().find(|run| run.id == run_id).expect("the run is recorded")
}

/// Assert the note a turn-start launch carries. The switch cause opens the note, which then names the history location
/// and the absolute paths of the previous turn's directory. The launch text starts with the note the run's handoff file
/// holds. Return the launch text.
fn assert_turn_start_note(
  stack: &Stack,
  session_id: &str,
  previous_run_id: &str,
  launched_run_id: &str,
  cause: &str,
) -> anyhow::Result<String> {
  let prompt = launch_text(stack, session_id, launched_run_id)?;
  let note = std::fs::read_to_string(
    stack.store().run_dir(session_id, launched_run_id).join(HANDOFF_NOTE_FILENAME),
  )?;
  assert!(prompt.starts_with(&format!("[Context reset: {cause}.\n")), "{prompt}");
  assert!(
    prompt.starts_with(&note),
    "the launch text opens with the handoff file's note:\n{prompt}\n--\n{note}"
  );
  assert!(note.contains(HISTORY_LOCATION_NOTE), "{note}");
  let session_dir = stack.store().session_dir(session_id);
  let chat_log = charliebot_store::layout::chat_events_path(&session_dir);
  let archives = charliebot_store::layout::archives_dir(&session_dir);
  let previous_dir = stack.store().run_dir(session_id, previous_run_id);
  assert!(note.contains(&format!("the session chat log at {}", chat_log.display())), "{note}");
  assert!(note.contains(&format!("its weekly archives at {}", archives.display())), "{note}");
  assert!(
    note.contains(&format!("the previous run's directory at {}", previous_dir.display())),
    "{note}"
  );
  assert!(
    !note.contains("failed"),
    "the turn-start note never calls the previous run failed: {note}"
  );
  Ok(prompt)
}

/// Register the run a turn start registers under its first control lock, with the switch's intent written to its
/// handoff file and no note or switch record after it: the state a crash between the two control locks leaves. Return
/// the run.
async fn register_pending_switch(
  stack: &Stack,
  session_id: &str,
  from: &str,
  to: &str,
  reason: &str,
) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(session_id, event_types::USER, "fix the failing test", "user", json!({}))
    .await?;
  let run = {
    let guard = stack.store().control_lock().await;
    let record = RunRecord {
      backend: Some(to.to_string()),
      model: Some(format!("{to}-model")),
      ..synthetic_run(session_id, "run-pending-switch", RunKind::ManagerTurn)
    };
    let run = stack.store().register_run_locked(&guard, session_id, record, None).await?;
    stack.dispatch.claim_input_batch_locked(&guard, session_id, &run.id, None)?;
    run
  };
  stack
    .store()
    .update_slot_fields(
      session_id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(), json!(to))]),
    )
    .await?;
  let intent = json!({
    "type": event_types::QUOTA_FAILOVER,
    "from": from,
    "to": to,
    "reason": reason,
    "set": AUTO_POOL_ID,
    "recovers_at": "",
  });
  std::fs::write(
    stack.store().run_dir(session_id, &run.id).join(HANDOFF_NOTE_FILENAME),
    intent.to_string(),
  )?;
  Ok(run.id)
}

/// The option's own quota bucket as the pool's ledger holds it at this instant, if it is out.
fn bucket(pool: &BackendPool, option: &str) -> anyhow::Result<Option<LedgerEntry>> {
  pool
    .ledger()
    .active(&QuotaBucketKey::Option { option_id: option.to_string() }, UtcDateTime::now())
}

/// The instant the option's own quota bucket is out until, or `None` when the option is selectable now.
fn cooled_until(pool: &BackendPool, option: &str) -> anyhow::Result<Option<time::OffsetDateTime>> {
  Ok(bucket(pool, option)?.map(|entry| entry.out_until.into_inner()))
}

/// The reset the spent-quota and near-exhaustion tests name. Its minute-resolution form is in the switch notes.
const FUTURE_RESET: &str = "2999-01-02T03:04:05Z";

/// Whether the near-exhaustion reading holds member-a at the 90% line. Only
/// `a_near_exhaustion_turn_start_switches_to_an_under_line_member` sets it, after that test's first turn has run.
static MEMBER_A_NEAR_EXHAUSTION: AtomicBool = AtomicBool::new(false);

/// Whether the reading holds member-a spent: its window is exhausted, so no run can take it.
/// Only `a_saturated_subscription_yields_its_session_and_a_new_one` sets it, after that test's first turn has run.
static MEMBER_A_SPENT: AtomicBool = AtomicBool::new(false);

/// The usage of a failover test: member-a's login reads `utilization` of its five-hour window while `flag` is set, and its
/// window resets at `FUTURE_RESET`. The other members read as open. Each test registers its own provider over its own
/// flag, so tests that run in parallel never read each other's reading.
struct StaticReadings {
  flag: &'static AtomicBool,
  utilization: f64,
}

impl AccountProvider for StaticReadings {
  fn provider_id(&self) -> &'static str {
    "fake_member"
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(vec![ProviderAccount { label: "main".to_string(), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    _label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(option_bucket(option))
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    _label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let held = option.id == MEMBER_A && self.flag.load(Ordering::SeqCst);
    let windows = if held {
      vec![QuotaWindowReading {
        utilization: self.utilization,
        resets_at: Some(UtcDateTime::parse(FUTURE_RESET)?),
        window_minutes: Some(300),
        scope: "*".to_string(),
      }]
    } else {
      Vec::new()
    };
    Ok(Some(AccountUsageReading {
      sampled_at: Some(now),
      windows,
      last_event_at: None,
      credentials_present: true,
      token_ttl_seconds: None,
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::default())
  }
}

/// The usage provider of the near-exhaustion test, registered for the test backend type.
fn register_near_reading(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let reading = StaticReadings { flag: &MEMBER_A_NEAR_EXHAUSTION, utilization: 0.92 };
  registry.account_provider(BACKEND_TYPE, Arc::new(reading))
}

/// The usage provider of the saturated-subscription test, registered for the test backend type.
fn register_spent_reading(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let reading = StaticReadings { flag: &MEMBER_A_SPENT, utilization: 1.0 };
  registry.account_provider(BACKEND_TYPE, Arc::new(reading))
}

/// A subscription member that was reset returns the session from its pay-as-you-go member. The turn starts on the
/// subscription member with a note that names the previous turn's directory and its summary, and the switch record
/// carries the summary `ok`.
#[tokio::test]
#[ignore = "integration"]
async fn a_subscription_reset_turn_start_hands_off_the_previous_turn() -> anyhow::Result<()> {
  let stack = subscription_reset_stack().await?;
  let session = auto_session(&stack, "auto-turn-start-reset").await?;
  let first = first_turn_on_payg(&stack, &session.id).await?;
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &first).backend.as_deref(), Some(MEMBER_A));
  let launched = run_with_id(&runs, &second);
  assert_eq!(launched.backend.as_deref(), Some(MEMBER_B));
  assert!(launched.retry_of_run_id.is_none(), "a turn start is not a retry");
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["to"], MEMBER_B);
  assert_eq!(switches[0]["set"], AUTO_POOL_ID);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_SUBSCRIPTION_RESET);
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);

  let prompt = assert_turn_start_note(
    &stack,
    &session.id,
    &first,
    &second,
    "pool 'auto' switched from member-a to member-b: subscription quota reset",
  )?;
  assert!(prompt.contains("Handoff summary:\n"), "{prompt}");
  assert!(prompt.contains("done (1):"), "{prompt}");
  assert!(prompt.contains("- $ Read "), "{prompt}");
  assert!(prompt.contains("in progress: $ Bash cargo test -p cron (no result yet)"), "{prompt}");
  assert!(prompt.contains("files: /synthetic/src/main.rs"), "{prompt}");
  Ok(())
}

/// A subscription member whose quota is spent at a turn start leaves for the pay-as-you-go member. The note names the
/// spent quota and when it resets, and the switch record carries the summary `ok`.
#[tokio::test]
#[ignore = "integration"]
async fn a_spent_quota_at_a_turn_start_leaves_the_subscription_member_with_its_reset()
-> anyhow::Result<()> {
  let stack = turn_start_stack(
    subscription(MEMBER_A, &finished_turn_script()),
    payg(MEMBER_B, &success_script()),
  )
  .await?;
  let session = auto_session(&stack, "auto-turn-start-quota").await?;
  let first = dispatch_turn(&stack, &session.id).await?;
  settle(&stack, &session.id).await?;
  record_out(&stack, MEMBER_A, Some(UtcDateTime::parse(FUTURE_RESET)?))?;
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &first).backend.as_deref(), Some(MEMBER_A));
  assert_eq!(run_with_id(&runs, &second).backend.as_deref(), Some(MEMBER_B));
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(switches[0]["recovers_at"], "2999-01-02T03:04+00:00");
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);
  assert_turn_start_note(
    &stack,
    &session.id,
    &first,
    &second,
    "pool 'auto' switched from member-a to member-b: the member's quota is spent, resets at 2999-01-02T03:04+00:00",
  )?;
  Ok(())
}

/// A subscription member near its quota line hands the session to an under-line subscription member at a turn start.
/// The reading's reset names the switch, and the note carries it.
#[tokio::test]
#[ignore = "integration"]
async fn a_near_exhaustion_turn_start_switches_to_an_under_line_member() -> anyhow::Result<()> {
  let reading: PackageRegistration = ("near-exhaustion-reading", register_near_reading);
  let stack = Stack::start_with_package(
    vec![
      subscription(MEMBER_A, &finished_turn_script()),
      subscription(MEMBER_B, &success_script()),
    ],
    Vec::new(),
    reading,
  )
  .await?;
  stack.write_access_key()?;
  let mut cfg = stack.cfg.as_ref().clone();
  cfg.backends.pools.push(auto_set());
  stack.replace_config(cfg)?;
  let session = auto_session(&stack, "auto-turn-start-near").await?;
  let first = dispatch_turn(&stack, &session.id).await?;
  settle(&stack, &session.id).await?;
  MEMBER_A_NEAR_EXHAUSTION.store(true, Ordering::SeqCst);
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &first).backend.as_deref(), Some(MEMBER_A));
  assert_eq!(run_with_id(&runs, &second).backend.as_deref(), Some(MEMBER_B));
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_NEAR_EXHAUSTION);
  assert_eq!(switches[0]["recovers_at"], "2999-01-02T03:04+00:00");
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);
  assert_turn_start_note(
    &stack,
    &session.id,
    &first,
    &second,
    "pool 'auto' switched from member-a to member-b: the member is near quota exhaustion, \
     resets at 2999-01-02T03:04+00:00",
  )?;
  Ok(())
}

/// A failed handoff assembly does not stop the turn start. The note, the switch record and the launch text state the
/// same unavailable reason, and the turn runs on the new member.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_turn_start_summary_still_starts_the_turn_and_states_the_reason()
-> anyhow::Result<()> {
  let stack = subscription_reset_stack().await?;
  let session = auto_session(&stack, "auto-turn-start-summary-unavailable").await?;
  let first = first_turn_on_payg(&stack, &session.id).await?;
  handoff::force_summary_failure_for_test(&first, "synthetic assembly failure");
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;
  handoff::clear_summary_failure_for_test(&first);

  assert_eq!(run_with_id(&runs, &second).backend.as_deref(), Some(MEMBER_B));
  assert_eq!(stack.wait_terminal(&session.id, &second).await?, RunOutcomeKind::Success);
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["summary"], "unavailable: synthetic assembly failure");
  let prompt = assert_turn_start_note(
    &stack,
    &session.id,
    &first,
    &second,
    "pool 'auto' switched from member-a to member-b: subscription quota reset",
  )?;
  assert!(prompt.contains("Handoff summary unavailable: synthetic assembly failure"), "{prompt}");
  Ok(())
}

/// A crash between a turn start's intent and its note leaves the run registered with the intent in its handoff file.
/// The launch finishes the note and records the switch before the turn starts.
#[tokio::test]
#[ignore = "integration"]
async fn a_pending_turn_start_intent_is_finished_before_the_launch() -> anyhow::Result<()> {
  let stack = subscription_reset_stack().await?;
  let session = auto_session(&stack, "auto-turn-start-pending").await?;
  let first = first_turn_on_payg(&stack, &session.id).await?;
  let launched = register_pending_switch(
    &stack,
    &session.id,
    MEMBER_A,
    MEMBER_B,
    event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
  )
  .await?;
  assert!(quota_failovers(&stack, &session.id)?.is_empty(), "the crash left no switch record");

  stack.adapter.call(&session.id, &[], Some(&launched)).await?;
  wait_for_launch(&stack, &session.id, &launched).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &launched).backend.as_deref(), Some(MEMBER_B));
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_SUBSCRIPTION_RESET);
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);
  assert_turn_start_note(
    &stack,
    &session.id,
    &first,
    &launched,
    "pool 'auto' switched from member-a to member-b: subscription quota reset",
  )?;
  Ok(())
}

/// An unreadable switch note does not block the run: the fallback keeps the session history location in its launch.
#[tokio::test]
#[ignore = "integration"]
async fn an_unreadable_turn_start_note_falls_back_to_the_history_location() -> anyhow::Result<()> {
  let stack = subscription_reset_stack().await?;
  let session = auto_session(&stack, "auto-turn-start-unreadable").await?;
  first_turn_on_payg(&stack, &session.id).await?;
  let launched = register_pending_switch(
    &stack,
    &session.id,
    MEMBER_A,
    MEMBER_B,
    event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
  )
  .await?;
  let note = stack.store().run_dir(&session.id, &launched).join(HANDOFF_NOTE_FILENAME);
  std::fs::remove_file(&note)?;
  std::fs::create_dir(&note)?;

  stack.adapter.call(&session.id, &[], Some(&launched)).await?;
  wait_for_launch(&stack, &session.id, &launched).await?;
  let prompt = launch_text(&stack, &session.id, &launched)?;
  assert!(prompt.contains(HISTORY_LOCATION_NOTE), "{prompt}");
  assert!(
    prompt.contains("this turn starts a fresh conversation, so read the session chat history"),
    "{prompt}"
  );
  assert!(
    !prompt.contains("Handoff summary:"),
    "the unreadable note's summary is not injected: {prompt}"
  );
  settle(&stack, &session.id).await?;
  Ok(())
}

/// A manual switch lands after a turn start's intent, and a restart comes before the launch. The launch still carries
/// its run's note, and the first turn after the manual switch carries no switch note.
#[tokio::test]
#[ignore = "integration"]
async fn a_pending_turn_start_survives_a_manual_switch_and_a_restart() -> anyhow::Result<()> {
  let stack = subscription_reset_stack().await?;
  let session = auto_session(&stack, "auto-turn-start-manual").await?;
  let first = first_turn_on_payg(&stack, &session.id).await?;
  let launched = register_pending_switch(
    &stack,
    &session.id,
    MEMBER_A,
    MEMBER_B,
    event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
  )
  .await?;
  // The operator moves the session to member-a by hand, which writes the switch's audit event.
  stack.store().switch_backend(&session.id, MEMBER_A).await?.expect("the session is recorded");
  stack
    .store()
    .persist_and_broadcast(
      &session.id,
      json!({"type": event_types::BACKEND_SWITCHED, "from": AUTO_POOL_ID, "to": MEMBER_A}),
    )
    .await?;

  let home = Arc::clone(&stack.home);
  drop(stack);
  let next = Stack::start_on_home_with_auto(
    home,
    vec![payg(MEMBER_A, &finished_turn_script()), subscription(MEMBER_B, &success_script())],
    Vec::new(),
    auto_set(),
  )
  .await?;
  next.write_access_key()?;
  next.adapter.call(&session.id, &[], Some(&launched)).await?;
  wait_for_launch(&next, &session.id, &launched).await?;
  settle(&next, &session.id).await?;

  let switches = quota_failovers(&next, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);
  assert_turn_start_note(
    &next,
    &session.id,
    &first,
    &launched,
    "pool 'auto' switched from member-a to member-b: subscription quota reset",
  )?;

  let after = dispatch_turn(&next, &session.id).await?;
  wait_for_launch(&next, &session.id, &after).await?;
  let runs = settle(&next, &session.id).await?;
  assert_eq!(run_with_id(&runs, &after).backend.as_deref(), Some(MEMBER_A));
  assert!(!next.store().run_dir(&session.id, &after).join(HANDOFF_NOTE_FILENAME).exists());
  assert!(!launch_text(&next, &session.id, &after)?.contains("pool 'auto' switched"));
  Ok(())
}

/// A turn that keeps its member starts no switch: it records no switch and writes no note, and its launch carries none.
#[tokio::test]
#[ignore = "integration"]
async fn a_turn_that_keeps_its_member_carries_no_switch_note() -> anyhow::Result<()> {
  let stack = turn_start_stack(
    subscription(MEMBER_A, &finished_turn_script()),
    subscription(MEMBER_B, &success_script()),
  )
  .await?;
  let session = auto_session(&stack, "auto-turn-kept").await?;
  let first = dispatch_turn(&stack, &session.id).await?;
  settle(&stack, &session.id).await?;
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &first).backend.as_deref(), Some(MEMBER_A));
  assert_eq!(
    run_with_id(&runs, &second).backend.as_deref(),
    Some(MEMBER_A),
    "the session keeps its member"
  );
  assert!(quota_failovers(&stack, &session.id)?.is_empty(), "a kept member records no switch");
  assert!(!stack.store().run_dir(&session.id, &second).join(HANDOFF_NOTE_FILENAME).exists());
  assert!(!launch_text(&stack, &session.id, &second)?.contains("pool 'auto' switched"));
  Ok(())
}

/// A subscription member whose window is spent cannot take a turn, so its session moves to the pay-as-you-go member at
/// the next turn, and a new session starts there. Warm stickiness holds only while the member is under the 90% line.
#[tokio::test]
#[ignore = "integration"]
async fn a_saturated_subscription_yields_its_session_and_a_new_one() -> anyhow::Result<()> {
  let reading: PackageRegistration = ("spent-reading", register_spent_reading);
  let stack = Stack::start_with_package(
    vec![subscription(MEMBER_A, &finished_turn_script()), payg(MEMBER_B, &success_script())],
    Vec::new(),
    reading,
  )
  .await?;
  stack.write_access_key()?;
  let mut cfg = stack.cfg.as_ref().clone();
  cfg.backends.pools.push(auto_set());
  stack.replace_config(cfg)?;
  let session = auto_session(&stack, "auto-reserved-kept").await?;
  let first = dispatch_turn(&stack, &session.id).await?;
  settle(&stack, &session.id).await?;
  MEMBER_A_SPENT.store(true, Ordering::SeqCst);
  let second = dispatch_turn(&stack, &session.id).await?;
  wait_for_launch(&stack, &session.id, &second).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(run_with_id(&runs, &first).backend.as_deref(), Some(MEMBER_A));
  assert_eq!(
    run_with_id(&runs, &second).backend.as_deref(),
    Some(MEMBER_B),
    "a spent member cannot take the session"
  );
  let switches = quota_failovers(&stack, &session.id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], MEMBER_A);
  assert_eq!(switches[0]["to"], MEMBER_B);
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_QUOTA_ERROR);

  let fresh = auto_session(&stack, "auto-reserved-new").await?;
  let new_turn = dispatch_turn(&stack, &fresh.id).await?;
  wait_for_launch(&stack, &fresh.id, &new_turn).await?;
  let new_runs = settle(&stack, &fresh.id).await?;
  assert_eq!(
    run_with_id(&new_runs, &new_turn).backend.as_deref(),
    Some(MEMBER_B),
    "a new session starts on pay-as-you-go while the subscription is spent"
  );
  Ok(())
}

/// A pool turn whose process logs a rejection and then ends with a clean result is one run: it has no retry and records
/// no quota failover, whatever its exit code.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_turn_that_ends_cleanly_after_a_rejection_is_one_run() -> anyhow::Result<()> {
  let rejected = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":4102462800.0}});
  let clean = json!({"type":"result","subtype":"success","is_error":false,"result":"done"});
  let script = scripted_process(
    &[
      rejected,
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}),
      clean,
    ],
    0,
  );
  let stack = auto_stack(&script, &success_script()).await?;
  let session = auto_session(&stack, "auto-clean-after-rejection").await?;
  let turn = dispatch_turn(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(runs.len(), 1, "a clean end starts no retry: {runs:?}");
  assert_eq!(run_with_id(&runs, &turn).backend.as_deref(), Some(MEMBER_A));
  assert!(
    quota_failovers(&stack, &session.id)?.is_empty(),
    "a clean end records no quota failover"
  );
  Ok(())
}
