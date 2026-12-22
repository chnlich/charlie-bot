//! The notices a child manager's parent gets for the manager run ends that plan 1's run-error notice does not cover: a
//! turn that never launched its process and ended on a quota handoff (E), a launched turn that ended on a quota end or
//! an exhausted pool (G), and a resumed manager turn that ended on an upstream error (F). Each test runs the production
//! path: the raw log ends in the upstream's own result line, and no error is injected.
//!
//! A run's terminal fact lands before its finish handoff, and the handoff sends a notice. A test that expects a notice
//! waits for the notice; a test that expects none waits a grace window after the terminal fact.

// The test futures in this file exceed rustc's default query depth: the boot pass launch steps
// lengthen
// the boot future these tests await inline (see review_chain.rs).
#![recursion_limit = "256"]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::config::{BackendOption, PoolBilling, PoolConfig, PoolMember, PoolRule};
use charliebot_core::event_types;
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, Launch, LaunchContext, LaunchRefused, MemberFailure, ResumeStyle,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::control_events::{self, ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::{TaskProfile, TaskSpec, TaskType, UtcDateTime};
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord};
use charliebot_tasks::completion::{RUN_NOT_RERUN_CLOSING, TRIGGER_RETRY_CLOSING};
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_ID, Stack, last_child_report, script_option, scripted_type, settle_until,
  stage_raw_error, synthetic_run, task_spec_markdown,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

/// A process identity no live process holds, for a run whose process ended before the boot.
const DEAD_PID: u32 = 424_901;
const DEAD_PID_START: &str = "1-424000";

/// The Auto pool of the pool tests, and its two members.
const AUTO_POOL_ID: &str = "auto";
const MEMBER_A: &str = "member-a";
const MEMBER_B: &str = "member-b";
/// The text a member's spent balance returns. It sorts as a spent quota, so the member is recorded out.
const QUOTA_ERROR: &str = "API Error: 402 Insufficient Balance";

/// How long a test that expects no notice waits after a run's terminal fact, for a late admission to land.
const NO_NOTICE_GRACE: Duration = Duration::from_millis(500);

/// The result line an upstream error ends a run with: the text the upstream sent, as the backend's translator reads it.
fn result_error_event(text: &str) -> Value {
  json!({"type": event_types::RESULT, "is_error": true, "result": text})
}

/// The run-error notices that `parent_id` holds for one run of `child_id`.
fn run_error_notices(
  stack: &Stack,
  parent_id: &str,
  child_id: &str,
  run_id: &str,
) -> anyhow::Result<Vec<Value>> {
  let notice_id = control_events::stable_run_error_notice_id(child_id, run_id);
  Ok(
    stack
      .run_event_values(parent_id)?
      .into_iter()
      .filter(|event| {
        event["type"] == event_types::AGENT_MESSAGE
          && event["id"].as_str() == Some(notice_id.as_str())
      })
      .collect(),
  )
}

/// Wait until the parent holds a run-error notice for the run, then return the notices it holds.
async fn wait_for_notice(
  stack: &Stack,
  parent_id: &str,
  child_id: &str,
  run_id: &str,
) -> anyhow::Result<Vec<Value>> {
  settle_until(|| Ok(!run_error_notices(stack, parent_id, child_id, run_id)?.is_empty())).await?;
  run_error_notices(stack, parent_id, child_id, run_id)
}

/// The content of the one notice, or a failure that names every notice found.
fn the_notice_text(notices: &[Value]) -> anyhow::Result<&str> {
  anyhow::ensure!(notices.len() == 1, "the parent holds one notice for the run: {notices:?}");
  notices[0]["content"].as_str().context("the notice carries its text")
}

/// The run's terminal outcome is recorded once the turn has ended.
async fn wait_for_run_end(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(session_id)?, run_id)?.is_some())
  })
  .await
}

/// Under a parent, a child manager's turn with one claimed input of `input_type` runs on a process that died unseen.
/// Its raw log ends in `result`, and the child's node pass resumes it. Returns the parent id, the child id and the run
/// id, once the resumed turn has ended.
async fn drained_child_turn(
  stack: &Stack,
  result: &Value,
  input_type: &str,
  input_actor: &str,
) -> anyhow::Result<(String, String, String)> {
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  let admitted = stack
    .dispatch
    .admit_input(&child.id, input_type, "run the turn", input_actor, json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let run_id = "run-turn";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    input_event_ids: vec![input_id],
    ..synthetic_run(&child.id, run_id, RunKind::ManagerTurn)
  };
  stack.register_with_task_spec(record, "synthetic manager turn").await?;
  stack.launch(&child.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  stage_raw_error(&stack.store().run_dir(&child.id, run_id), result, Duration::from_secs(3600))?;
  stack.node_pass(&child.id).await?;
  wait_for_run_end(stack, &child.id, run_id).await?;
  Ok((parent.id, child.id, run_id.to_string()))
}

/// F1: a resumed child manager turn ends on a bare upstream error text. The parent gets one notice that carries the
/// text, the run id and the consumed input, and the run ends failed.
#[tokio::test]
#[ignore = "integration"]
async fn f1_a_resumed_turn_on_a_bare_upstream_error_notifies_the_parent_once() -> anyhow::Result<()>
{
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let (parent, child, run_id) = drained_child_turn(
    &stack,
    &result_error_event("no deployments available"),
    event_types::USER,
    ACTOR_USER,
  )
  .await?;

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains("no deployments available"), "{content}");
  assert!(content.contains(&run_id), "{content}");
  assert!(content.contains(&format!("- {} ", event_types::USER)), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  let events = stack.run_events(&child)?;
  assert_eq!(run_records::terminal_outcome(&events, &run_id)?, Some(RunOutcomeKind::Failed));
  Ok(())
}

/// F1g: a gateway's rejection text, which the quota classification reads, ends a resumed child manager turn. The
/// finish recorder sends the parent's one notice after it records the model's recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn f1g_a_resumed_turn_on_a_gateway_quota_rejection_notifies_the_parent_once()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let text = "API Error: Request rejected (429) · No deployments available for selected model";
  let (parent, child, run_id) =
    drained_child_turn(&stack, &result_error_event(text), event_types::USER, ACTOR_USER).await?;

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  let cfg = stack.features.config.get()?;
  let selector = stack.pool.selector(&cfg);
  let exhausted =
    selector.exhausted_message(BACKEND_ID, &SelectionContext::new(UtcDateTime::now()))?;
  assert!(content.contains(&exhausted), "{content}");
  Ok(())
}

/// F2: an upstream 401 ends a resumed child manager turn that claimed a scheduled trigger. The parent's one notice
/// names the cron owner's retry as the closing line, since the turn handed the trigger over.
#[tokio::test]
#[ignore = "integration"]
async fn f2_a_resumed_turn_on_a_401_with_a_trigger_names_the_cron_retry() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let (parent, child, run_id) = drained_child_turn(
    &stack,
    &result_error_event("API Error: 401 Unauthorized"),
    event_types::SCHEDULED_TRIGGER,
    ACTOR_SYSTEM,
  )
  .await?;

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains("API Error: 401 Unauthorized"), "{content}");
  assert!(content.contains(&format!("- {} ", event_types::SCHEDULED_TRIGGER)), "{content}");
  assert!(content.ends_with(TRIGGER_RETRY_CLOSING), "{content}");
  Ok(())
}

/// F3: a restart after the resumed turn's notice admits no second notice: the run ended, so no resume reruns it.
#[tokio::test]
#[ignore = "integration"]
async fn f3_a_restart_after_the_resumed_turn_notice_admits_no_second_notice() -> anyhow::Result<()>
{
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let (parent, child, run_id) = drained_child_turn(
    &stack,
    &result_error_event("no deployments available"),
    event_types::USER,
    ACTOR_USER,
  )
  .await?;
  wait_for_notice(&stack, &parent, &child, &run_id).await?;
  stack.boot().await?;

  let notices = run_error_notices(&stack, &parent, &child, &run_id)?;
  assert_eq!(notices.len(), 1, "{notices:?}");
  Ok(())
}

/// F4: a resumed root manager turn ends on an upstream error. It has no parent, so the error shows on the session and
/// the run ends failed; no notice is admitted anywhere.
#[tokio::test]
#[ignore = "integration"]
async fn f4_a_resumed_root_turn_shows_its_error_and_notifies_no_one() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let root = stack.node("root", None, TaskProfile::Manager, None).await?;
  let admitted = stack
    .dispatch
    .admit_input(&root.id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let run_id = "run-turn";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    input_event_ids: vec![input_id],
    ..synthetic_run(&root.id, run_id, RunKind::ManagerTurn)
  };
  stack.register_with_task_spec(record, "synthetic manager turn").await?;
  stack.launch(&root.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  let result = result_error_event("no deployments available");
  stage_raw_error(&stack.store().run_dir(&root.id, run_id), &result, Duration::from_secs(3600))?;
  stack.node_pass(&root.id).await?;
  wait_for_run_end(&stack, &root.id, run_id).await?;

  let events = stack.run_event_values(&root.id)?;
  assert!(
    events.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR
      && event["content"].as_str().is_some_and(|text| text.contains("no deployments available"))),
    "the root session shows the error: {events:?}"
  );
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&root.id)?, run_id)?,
    Some(RunOutcomeKind::Failed)
  );
  Ok(())
}

/// A backend type whose every launch is refused on a spent quota, as an account placement refuses one.
struct SpentQuotaLifecycle;

impl BackendLifecycle for SpentQuotaLifecycle {
  fn place<'a>(&'a self, _ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async {
      Err(LaunchRefused {
        message: "quota exhausted".to_string(),
        failure: MemberFailure::Quota,
        resets_at: None,
      })
    })
  }
}

fn register_spent_quota(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(scripted_type(
    "spent_quota",
    BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      review_image_reads: charliebot_services::backend::ReviewImageReads::None,
    },
    Some(Arc::new(SpentQuotaLifecycle)),
  ))
}

/// E3: a child manager whose launch is refused on a spent quota never started its process. Its parent hears the refusal
/// once, with the input the turn consumed.
#[tokio::test]
#[ignore = "integration"]
async fn e3_a_child_manager_refused_at_launch_on_a_spent_quota_notifies_its_parent_once()
-> anyhow::Result<()> {
  let (stack, parent, child) = spent_quota_stack_with_child().await?;
  let run_id = refuse_child_turn(&stack, &child).await?;

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains("quota exhausted"), "{content}");
  assert!(content.contains(&format!("- {} ", event_types::USER)), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  Ok(())
}

/// E9: a child manager's launch is refused on a spent quota while its turn holds a child report. A report carries its
/// text in `summary` and has no `content`, so the parent's notice quotes the report and the refusal reaches the parent.
#[tokio::test]
#[ignore = "integration"]
async fn e9_a_refused_turn_that_holds_a_child_report_notifies_its_parent_once() -> anyhow::Result<()>
{
  let (stack, parent, child) = spent_quota_stack_with_child().await?;
  let grandchild = stack.node("grandchild", Some(&child), TaskProfile::Worker, None).await?;
  let source = stack.dispatch.report_source_event(&grandchild.id, "task")?;
  stack
    .dispatch
    .deliver_child_report(
      &grandchild.id,
      source,
      "blocked",
      "the review ended blocked",
      None,
      Some(child.as_str()),
    )
    .await?;
  let decision = stack.dispatch.dispatch_pending(&child).await?;
  let run_id = decision["run_id"].as_str().context("the child's turn launched a run")?.to_string();

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains(&format!("- {} ", event_types::CHILD_REPORT)), "{content}");
  assert!(content.contains("the review ended blocked"), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  Ok(())
}

/// F5: a resumed turn that relays to another login whose every place is refused on a spent quota ends on that refusal,
/// and its parent gets one notice for the quota end. The relay runs only when the run holds a native session id, which
/// the raw log carries on its result event.
#[tokio::test]
#[ignore = "integration"]
async fn f5_a_resumed_relay_refused_on_a_spent_quota_notifies_its_parent_once() -> anyhow::Result<()>
{
  let option = BackendOption {
    backend_type: "spent_quota".to_string(),
    ..script_option(BACKEND_ID, "exit 0")
  };
  let stack = Stack::start_with_package(
    vec![option],
    vec![BACKEND_ID.to_string()],
    ("spent_quota", register_spent_quota),
  )
  .await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  let admitted = stack
    .dispatch
    .admit_input(&child.id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let run_id = "run-turn";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    input_event_ids: vec![input_id],
    ..synthetic_run(&child.id, run_id, RunKind::ManagerTurn)
  };
  stack.register_with_task_spec(record, "synthetic manager turn").await?;
  stack.launch(&child.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "done", "session_id": "native-f5"});
  stage_raw_error(&stack.store().run_dir(&child.id, run_id), &result, Duration::from_secs(3600))?;
  stack.node_pass(&child.id).await?;
  wait_for_run_end(&stack, &child.id, run_id).await?;

  let notices = wait_for_notice(&stack, &parent.id, &child.id, run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains("quota exhausted"), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  Ok(())
}

/// The script of a process that prints the spent-quota result line and exits on failure.
fn spent_quota_script() -> String {
  let result = json!({"type": event_types::RESULT, "subtype": "error", "is_error": true, "result": QUOTA_ERROR});
  format!("printf '%s\\n' '{}'\nexit 1\n", result.to_string().replace('\'', r"'\''"))
}

/// E4: a manager turn that launched its process and then ends on a spent quota is a live end. Its parent hears one
/// notice for the run, naming the model's availability and the input the turn consumed. The finish recorder sends G
/// after it records the recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn e4_a_launched_turn_that_ends_on_a_spent_quota_notifies_its_parent_once()
-> anyhow::Result<()> {
  let stack = Stack::start(&spent_quota_script()).await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  stack
    .dispatch
    .admit_input(&child.id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&child.id).await?;
  let run_id = decision["run_id"].as_str().context("the child's turn launched a run")?.to_string();
  wait_for_run_end(&stack, &child.id, &run_id).await?;

  let notices = wait_for_notice(&stack, &parent.id, &child.id, &run_id).await?;
  let content = the_notice_text(&notices)?;
  let cfg = stack.features.config.get()?;
  let selector = stack.pool.selector(&cfg);
  let exhausted =
    selector.exhausted_message(BACKEND_ID, &SelectionContext::new(UtcDateTime::now()))?;
  assert!(content.contains(&exhausted), "{content}");
  assert!(content.contains(&format!("- {} ", event_types::USER)), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  tokio::time::sleep(NO_NOTICE_GRACE).await;
  assert_eq!(
    run_error_notices(&stack, &parent.id, &child.id, &run_id)?.len(),
    1,
    "one notice per run"
  );

  let errors = stack
    .run_event_values(&child.id)?
    .into_iter()
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .collect::<Vec<_>>();
  assert_eq!(errors.len(), 1, "{errors:?}");
  assert!(
    errors[0]["content"].as_str().is_some_and(|text| text.contains(QUOTA_ERROR)),
    "{errors:?}"
  );
  Ok(())
}

/// G1: a launched root turn that ends on a spent quota shows its error on the session and sends no notice: the root has
/// no parent to tell.
#[tokio::test]
#[ignore = "integration"]
async fn g1_a_launched_root_turn_that_ends_on_a_spent_quota_notifies_no_one() -> anyhow::Result<()>
{
  let stack = Stack::start(&spent_quota_script()).await?;
  stack.write_access_key()?;
  let root = stack.node("root", None, TaskProfile::Manager, None).await?;
  stack
    .dispatch
    .admit_input(&root.id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&root.id).await?;
  let run_id = decision["run_id"].as_str().context("the root's turn launched a run")?.to_string();
  wait_for_run_end(&stack, &root.id, &run_id).await?;
  tokio::time::sleep(NO_NOTICE_GRACE).await;

  let events = stack.run_event_values(&root.id)?;
  let errors = events.iter().filter(|event| event["type"] == event_types::ASSISTANT_ERROR).count();
  assert_eq!(errors, 1, "the root shows its error once: {events:?}");
  assert!(!events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE), "{events:?}");
  Ok(())
}

/// The Auto pool of the pool tests: both members run `script`.
async fn pool_stack(script: &str) -> anyhow::Result<Stack> {
  let auto = PoolConfig {
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    rule: PoolRule::Priority,
    members: vec![
      PoolMember { backend: MEMBER_A.to_string() },
      PoolMember { backend: MEMBER_B.to_string() },
    ],
    visible: true,
  };
  let options = [MEMBER_A, MEMBER_B]
    .map(|id| BackendOption {
      billing: Some(PoolBilling::Subscription),
      ..script_option(id, script)
    })
    .to_vec();
  let stack = Stack::start_with_auto(options, Vec::new(), auto).await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// Record a pool member out until the far-future reset, as a quota end of the member does.
fn record_out(stack: &Stack, member: &str) -> anyhow::Result<()> {
  let cfg = stack.features.config.get()?;
  stack
    .pool
    .record_member_failure(
      &cfg,
      member,
      charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
      QUOTA_ERROR,
      Some(UtcDateTime::parse("2999-01-02T03:04:05Z")?),
    )
    .map(|_| ())
}

/// Under a parent on the Auto pool, a child manager's turn runs on member A. The turn's process died unseen with a
/// spent-quota line as its last raw line, and the child's node pass resumes it. Returns the parent id, the child id and
/// the run id, once the resumed turn has ended.
async fn drained_pool_turn(stack: &Stack) -> anyhow::Result<(String, String, String)> {
  let parent = stack.node_on("pool-parent", None, TaskProfile::Manager, None, AUTO_POOL_ID).await?;
  let child =
    stack.node_on("pool-child", Some(&parent.id), TaskProfile::Manager, None, AUTO_POOL_ID).await?;
  let admitted = stack
    .dispatch
    .admit_input(&child.id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let run_id = "run-turn";
  let record = RunRecord {
    backend: Some(MEMBER_A.to_string()),
    model: Some(format!("{MEMBER_A}-model")),
    input_event_ids: vec![input_id],
    ..synthetic_run(&child.id, run_id, RunKind::ManagerTurn)
  };
  stack.register_with_task_spec(record, "synthetic manager turn").await?;
  stack.launch(&child.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  let result = result_error_event(QUOTA_ERROR);
  stage_raw_error(&stack.store().run_dir(&child.id, run_id), &result, Duration::from_secs(3600))?;
  stack.node_pass(&child.id).await?;
  wait_for_run_end(stack, &child.id, run_id).await?;
  Ok((parent.id, child.id, run_id.to_string()))
}

/// F6e: a resumed pool turn whose spent quota leaves no selectable member notifies its parent once. Member B is out
/// before the restart, so the member A end exhausts the pool, and the input is already consumed.
#[tokio::test]
#[ignore = "integration"]
async fn f6e_a_resumed_pool_turn_that_exhausts_its_pool_notifies_the_parent_once()
-> anyhow::Result<()> {
  let stack = pool_stack("exit 0").await?;
  record_out(&stack, MEMBER_B)?;
  let (parent, child, run_id) = drained_pool_turn(&stack).await?;

  let notices = wait_for_notice(&stack, &parent, &child, &run_id).await?;
  let content = the_notice_text(&notices)?;
  assert!(content.contains("has no selectable member"), "{content}");
  assert!(content.contains(&format!("- {} ", event_types::USER)), "{content}");
  assert!(content.ends_with(RUN_NOT_RERUN_CLOSING), "{content}");
  Ok(())
}

/// F6m: a resumed pool turn whose spent quota moves its input to the next member sends its parent nothing. The retry
/// runs the same input on member B and ends there.
#[tokio::test]
#[ignore = "integration"]
async fn f6m_a_resumed_pool_turn_that_moves_to_the_next_member_notifies_no_one()
-> anyhow::Result<()> {
  let stack = pool_stack("exit 0").await?;
  let (parent, child, run_id) = drained_pool_turn(&stack).await?;

  settle_until(|| {
    let events = stack.run_events(&child)?;
    for run in stack.store().list_run_records_sync(&child)? {
      if run.retry_of_run_id.as_deref() == Some(run_id.as_str())
        && run_records::terminal_outcome(&events, &run.id)?.is_some()
      {
        return Ok(true);
      }
    }
    Ok(false)
  })
  .await?;
  assert!(run_error_notices(&stack, &parent, &child, &run_id)?.is_empty());
  Ok(())
}

/// The task spec of a script-run worker.
fn worker_spec() -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown("synthetic worker task"),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  }
}

/// E8: a worker whose pool has every member out at turn start ends its turn with the exhausted error. Its parent hears
/// nothing: the unstarted-turn notice covers manager sessions only.
#[tokio::test]
#[ignore = "integration"]
async fn e8_an_exhausted_worker_turn_notifies_no_one() -> anyhow::Result<()> {
  let stack = pool_stack("exit 0").await?;
  record_out(&stack, MEMBER_A)?;
  record_out(&stack, MEMBER_B)?;
  let parent = stack.node_on("pool-parent", None, TaskProfile::Manager, None, AUTO_POOL_ID).await?;
  let worker = stack
    .node_on(
      "pool-worker",
      Some(&parent.id),
      TaskProfile::Worker,
      Some(worker_spec()),
      AUTO_POOL_ID,
    )
    .await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "run the script", ACTOR_USER, json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&worker.id).await?;
  let run_id = decision["run_id"].as_str().context("the worker's turn names a run")?.to_string();
  wait_for_run_end(&stack, &worker.id, &run_id).await?;
  tokio::time::sleep(NO_NOTICE_GRACE).await;

  assert!(run_error_notices(&stack, &parent.id, &worker.id, &run_id)?.is_empty());
  assert!(stack.child_reports(&parent.id)?.is_empty());
  Ok(())
}

/// F7: a resumed worker turn that ends on an upstream error reports to its manager as a failed child report, as a
/// first launch does, and sends no run-error notice.
#[tokio::test]
#[ignore = "integration"]
async fn f7_a_resumed_worker_turn_reports_a_failure_and_sends_no_run_error_notice()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(worker_spec())).await?;
  let admitted = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "run the script", ACTOR_USER, json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let run_id = "run-worker";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    input_event_ids: vec![input_id],
    ..synthetic_run(&worker.id, run_id, RunKind::Work)
  };
  stack.register_with_task_spec(record, "synthetic script run").await?;
  stack.launch(&worker.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  let result = result_error_event("no deployments available");
  stage_raw_error(&stack.store().run_dir(&worker.id, run_id), &result, Duration::from_secs(3600))?;
  stack.node_pass(&worker.id).await?;
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  let report = last_child_report(&stack, &manager.id)?;
  assert!(report.to_string().contains("no deployments available"), "{report}");
  assert!(run_error_notices(&stack, &manager.id, &worker.id, run_id)?.is_empty());
  Ok(())
}

/// E7: a run-error notice to a parent that is already archived is skipped. The archived parent takes no input, so the
/// notice path returns success and the parent holds no notice for the run.
#[tokio::test]
#[ignore = "integration"]
async fn e7_a_run_error_notice_to_an_archived_parent_is_skipped() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  archive_session(&stack, &parent.id).await?;

  let completion = stack.completion.clone();
  completion
    .notify_initiator_of_run_error(&child.id, "run-closed", QUOTA_ERROR, &[], RUN_NOT_RERUN_CLOSING)
    .await?;

  assert!(run_error_notices(&stack, &parent.id, &child.id, "run-closed")?.is_empty());
  let child_notices = stack
    .run_event_values(&parent.id)?
    .into_iter()
    .filter(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event["from_session"] == child.id.as_str()
    })
    .count();
  assert_eq!(child_notices, 0);
  Ok(())
}

/// A child manager under a parent, on the spent-quota backend. Returns the stack, the parent id and the child id.
async fn spent_quota_stack_with_child() -> anyhow::Result<(Stack, String, String)> {
  let option = BackendOption {
    backend_type: "spent_quota".to_string(),
    ..script_option(BACKEND_ID, "exit 0")
  };
  let stack = Stack::start_with_package(
    vec![option],
    vec![BACKEND_ID.to_string()],
    ("spent_quota", register_spent_quota),
  )
  .await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  Ok((stack, parent.id, child.id))
}

/// Admits one user input to `child_id` and dispatches it, which the spent-quota backend refuses at launch. Returns the
/// refused run's id.
async fn refuse_child_turn(stack: &Stack, child_id: &str) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(child_id, event_types::USER, "run the turn", ACTOR_USER, json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(child_id).await?;
  Ok(decision["run_id"].as_str().context("the child's turn launched a run")?.to_string())
}

/// Archives `session_id` through its own close event, as the user's archive does.
async fn archive_session(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  let close = control_events::archived_close_event(
    session_id,
    "archive-parent",
    "archived by the user",
    None,
    None,
    None,
    ACTOR_USER,
    &[],
    &[],
  );
  let guard = stack.store().control_lock().await;
  stack.store().append_control_fact(&guard, session_id, close).await?;
  drop(guard);
  stack.store().invalidate_tree_index();
  Ok(())
}

/// The `refused_turn_notice` lines the test thread logged, as their recorded fields.
fn refused_turn_notice_lines(events: &RecordedEvents) -> Vec<BTreeMap<String, String>> {
  events.events().into_iter().filter(|event| event["message"] == "refused_turn_notice").collect()
}

/// E: the notice a refused launch sends logs one `refused_turn_notice` line that names the child, the parent, the run,
/// the notice id and the part `e`.
#[tokio::test]
#[ignore = "integration"]
async fn e3_the_refused_launch_notice_logs_one_refused_turn_notice_line() -> anyhow::Result<()> {
  let events = RecordedEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  let (stack, parent, child) = spent_quota_stack_with_child().await?;
  let run_id = refuse_child_turn(&stack, &child).await?;
  wait_for_notice(&stack, &parent, &child, &run_id).await?;

  settle_until(|| Ok(!refused_turn_notice_lines(&events).is_empty())).await?;
  let lines = refused_turn_notice_lines(&events);
  assert_eq!(lines.len(), 1, "{lines:?}");
  assert_eq!(lines[0]["session_id"], child);
  assert_eq!(lines[0]["parent_id"], parent);
  assert_eq!(lines[0]["run_id"], run_id);
  assert_eq!(lines[0]["notice_id"], control_events::stable_run_error_notice_id(&child, &run_id));
  assert_eq!(lines[0]["part"], "e");
  Ok(())
}

/// A run-error notice is admitted once for a stable run id. A repeated end and a notice to an archived parent add no
/// input, so the refused-turn line has no new notice to log. The production launch does not start a run under an
/// archived parent, so the skip is tested on the notice itself.
#[tokio::test]
#[ignore = "integration"]
async fn a_run_error_notice_is_admitted_once_and_skipped_for_an_archived_parent()
-> anyhow::Result<()> {
  let (stack, parent, child) = spent_quota_stack_with_child().await?;
  let completion = stack.completion.clone();

  completion
    .notify_initiator_of_run_error(&child, "run-1", QUOTA_ERROR, &[], RUN_NOT_RERUN_CLOSING)
    .await?;
  assert_eq!(run_error_notices(&stack, &parent, &child, "run-1")?.len(), 1);
  completion
    .notify_initiator_of_run_error(&child, "run-1", QUOTA_ERROR, &[], RUN_NOT_RERUN_CLOSING)
    .await?;
  assert_eq!(run_error_notices(&stack, &parent, &child, "run-1")?.len(), 1);
  archive_session(&stack, &parent).await?;
  completion
    .notify_initiator_of_run_error(&child, "run-2", QUOTA_ERROR, &[], RUN_NOT_RERUN_CLOSING)
    .await?;
  assert!(run_error_notices(&stack, &parent, &child, "run-2")?.is_empty());
  Ok(())
}

/// F: a resumed turn's notice logs one `refused_turn_notice` line with the part `f`, and a restart that replays the
/// run's end logs no second line.
#[tokio::test]
#[ignore = "integration"]
async fn f1_the_resumed_notice_logs_one_refused_turn_notice_line_and_a_restart_logs_none()
-> anyhow::Result<()> {
  let events = RecordedEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let (parent, child, run_id) = drained_child_turn(
    &stack,
    &result_error_event("no deployments available"),
    event_types::USER,
    ACTOR_USER,
  )
  .await?;
  wait_for_notice(&stack, &parent, &child, &run_id).await?;

  settle_until(|| Ok(!refused_turn_notice_lines(&events).is_empty())).await?;
  stack.boot().await?;
  tokio::time::sleep(NO_NOTICE_GRACE).await;
  let lines = refused_turn_notice_lines(&events);
  assert_eq!(lines.len(), 1, "{lines:?}");
  assert_eq!(lines[0]["session_id"], child);
  assert_eq!(lines[0]["parent_id"], parent);
  assert_eq!(lines[0]["run_id"], run_id);
  assert_eq!(lines[0]["notice_id"], control_events::stable_run_error_notice_id(&child, &run_id));
  assert_eq!(lines[0]["part"], "f");
  Ok(())
}
