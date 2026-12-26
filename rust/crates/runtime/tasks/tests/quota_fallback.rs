//! A manager session whose own backend is out of quota still handles every input: it runs on the default manager pool,
//! or waits for the earliest recovery and runs once. A policy refusal moves the input on the same way, and ends it
//! once no backend is left that has not refused it.

use std::time::{Duration, Instant};

use charliebot_agents::quota_ledger::CooldownReason;
use charliebot_core::config::{PoolConfig, PoolMember, PoolRule};
use charliebot_core::event_types;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::LAUNCH_TEXT_FILENAME;
use charliebot_store::run_records::{self, RunRecord};
use charliebot_store::{CreateTask, TaskCaller, control_events};
use charliebot_tasks::test_support::recovery_support::{Stack, script_option, settle_until};
use serde_json::{Map, Value, json};

/// The default manager pool: `backends.calls.new_session` names it.
const DEFAULT: &str = "default-model";
/// The session's own model.
const OWN: &str = "own-model";
/// An own pool of two members.
const OWN_POOL: &str = "own-pool";
const RESET: &str = "2999-01-02T03:00:00Z";
const AFTER_RESET: &str = "2999-01-02T03:01:00Z";

fn answer(text: &str) -> String {
  let events = [
    json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}}),
    json!({"type":"result","subtype":"success","result":text}),
  ];
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  format!("cat <<'CB_EVENTS'\n{lines}\nCB_EVENTS\nexit 0\n")
}

/// A process that ends on a spent quota.
fn spent_quota() -> String {
  let event = json!({"type":"result","subtype":"error","is_error":true,"result":"API Error: 402 Insufficient Balance"});
  format!("cat <<'CB_EVENTS'\n{event}\nCB_EVENTS\nexit 1\n")
}

/// A process that ends on a model route's policy refusal.
fn policy_refusal() -> String {
  let text = "API Error: 403 Request rejected in accordance with our terms of use and policies.";
  let event = json!({"type":"result","subtype":"error","is_error":true,"result":text});
  format!("cat <<'CB_EVENTS'\n{event}\nCB_EVENTS\nexit 1\n")
}

fn options_with(
  default_script: &str,
  own_script: &str,
) -> Vec<charliebot_core::config::BackendOption> {
  vec![script_option(DEFAULT, default_script), script_option(OWN, own_script)]
}

fn options(own_script: &str) -> Vec<charliebot_core::config::BackendOption> {
  options_with(&answer("default answered"), own_script)
}

fn own_pool() -> PoolConfig {
  PoolConfig {
    fallback: Vec::new(),
    id: OWN_POOL.to_string(),
    label: "Own pool".to_string(),
    rule: PoolRule::Priority,
    members: vec![PoolMember { backend: OWN.to_string() }],
    visible: true,
  }
}

/// The default manager pool is the rotate list's first member, `DEFAULT`.
async fn stack(own_script: &str) -> anyhow::Result<Stack> {
  stack_with(&answer("default answered"), own_script).await
}

async fn stack_with(default_script: &str, own_script: &str) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_auto(
    options_with(default_script, own_script),
    vec![DEFAULT.to_string()],
    own_pool(),
  )
  .await?;
  stack.write_access_key()?;
  Ok(stack)
}

async fn manager(stack: &Stack, backend: &str) -> anyhow::Result<SessionMetadata> {
  Ok(
    stack
      .store()
      .create_task(
        CreateTask {
          request_id: "quota-manager".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Quota session".to_string()),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?,
  )
}

fn put_out(stack: &Stack, option: &str, until: &str) -> anyhow::Result<()> {
  put_out_for(stack, option, CooldownReason::QuotaError, until)
}

fn put_out_for(
  stack: &Stack,
  option: &str,
  reason: CooldownReason,
  until: &str,
) -> anyhow::Result<()> {
  let bucket = QuotaBucketKey::Option { option_id: option.to_string() };
  stack.pool.ledger().record(
    bucket,
    reason,
    "spent",
    Some(UtcDateTime::parse(until)?),
    UtcDateTime::now(),
  )?;
  Ok(())
}

async fn admit(stack: &Stack, session_id: &str, kind: &str, text: &str) -> anyhow::Result<()> {
  let actor = if kind == event_types::USER { "user" } else { control_events::ACTOR_SYSTEM };
  stack.dispatch.admit_input(session_id, kind, text, actor, json!({})).await?;
  stack.dispatch.dispatch_pending(session_id).await?;
  Ok(())
}

/// Wait until `count` runs are registered and each has a terminal fact.
async fn settle(stack: &Stack, session_id: &str, count: usize) -> anyhow::Result<Vec<RunRecord>> {
  let deadline = Instant::now() + Duration::from_secs(120);
  loop {
    let events = stack.run_events(session_id)?;
    let runs = stack.run_records(session_id)?;
    let done = runs
      .iter()
      .map(|run| run_records::terminal_outcome(&events, &run.id))
      .collect::<charliebot_store::StoreResult<Vec<_>>>()?
      .into_iter()
      .all(|outcome| outcome.is_some());
    if done && runs.len() >= count {
      return Ok(runs);
    }
    anyhow::ensure!(Instant::now() < deadline, "runs did not settle: {runs:?}");
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

fn events_of(stack: &Stack, session_id: &str, kind: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack.run_event_values(session_id)?.into_iter().filter(|event| event["type"] == kind).collect(),
  )
}

fn lines(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<String>> {
  Ok(
    events_of(stack, session_id, event_types::MODEL_FALLBACK_NOTICE)?
      .into_iter()
      .map(|event| event["content"].as_str().unwrap_or_default().to_string())
      .collect(),
  )
}

/// The first run and its retry. Run records list by id.
fn original_and_retry(runs: &[RunRecord]) -> (&RunRecord, &RunRecord) {
  let original = runs.iter().find(|run| run.retry_of_run_id.is_none()).expect("the first run");
  let retry = runs.iter().find(|run| run.retry_of_run_id.is_some()).expect("the retry run");
  (original, retry)
}

fn backends(runs: &[RunRecord]) -> Vec<&str> {
  runs.iter().filter_map(|run| run.backend.as_deref()).collect()
}

#[tokio::test]
#[ignore = "integration"]
async fn a_model_out_of_quota_answers_each_input_on_the_default_pool_and_returns()
-> anyhow::Result<()> {
  let stack = stack(&answer("own answered")).await?;
  let session = manager(&stack, OWN).await?;
  put_out(&stack, OWN, RESET)?;

  admit(&stack, &session.id, event_types::SCHEDULED_TRIGGER, "scheduled check").await?;
  settle(&stack, &session.id, 1).await?;
  admit(&stack, &session.id, event_types::USER, "and a message").await?;
  let runs = settle(&stack, &session.id, 2).await?;

  assert_eq!(backends(&runs), [DEFAULT, DEFAULT]);
  assert!(stack.dispatch.pending_inputs(&session.id)?.is_empty());
  let said = lines(&stack, &session.id)?;
  assert_eq!(said.len(), 1, "one line per change of the answering backend: {said:?}");
  assert!(said[0].starts_with(&format!("{OWN} is out of quota until 2999-01-02")), "{said:?}");
  let notice = events_of(&stack, &session.id, event_types::MODEL_FALLBACK_NOTICE)?.remove(0);
  let own = notice[event_types::CONFIGURED_MODEL].as_str().expect("the notice names the model");
  let answering = notice[event_types::SERVED_MODELS][0].as_str().expect("and the one answering");
  assert!(said[0].starts_with(&format!("{own} is ")), "{said:?}");
  assert!(said[0].contains(&format!(". {answering} answers ")), "{said:?}");
  assert!(events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?.is_empty());
  let prompt = std::fs::read_to_string(
    stack.store().run_dir(&session.id, &runs[0].id).join(LAUNCH_TEXT_FILENAME),
  )?;
  assert!(prompt.contains(&format!("This turn runs on {DEFAULT}, not on {OWN}")), "{prompt}");

  stack.adapter.set_quota_clock_for_test(UtcDateTime::parse(AFTER_RESET)?);
  admit(&stack, &session.id, event_types::USER, "after the reset").await?;
  let runs = settle(&stack, &session.id, 3).await?;
  let latest = runs.iter().max_by_key(|run| run.started_at).expect("a run");
  assert_eq!(latest.backend.as_deref(), Some(OWN));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_model_whose_access_is_refused_answers_on_the_default_pool() -> anyhow::Result<()> {
  let stack = stack(&answer("own answered")).await?;
  let session = manager(&stack, OWN).await?;
  put_out_for(&stack, OWN, CooldownReason::AccessRefused, RESET)?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  let runs = settle(&stack, &session.id, 1).await?;
  assert_eq!(backends(&runs), [DEFAULT]);
  let said = lines(&stack, &session.id)?;
  assert!(said[0].contains("is unavailable (login or access refused)"), "{said:?}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pool_with_every_member_out_runs_on_the_default_pool() -> anyhow::Result<()> {
  let stack = stack(&answer("own answered")).await?;
  let session = manager(&stack, OWN_POOL).await?;
  put_out(&stack, OWN, RESET)?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  let runs = settle(&stack, &session.id, 1).await?;
  assert_eq!(backends(&runs), [DEFAULT]);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_quota_end_mid_run_runs_the_same_inputs_once_on_the_default_pool() -> anyhow::Result<()> {
  let stack = stack(&spent_quota()).await?;
  let session = manager(&stack, OWN).await?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  let runs = settle(&stack, &session.id, 2).await?;

  assert_eq!(runs.len(), 2);
  let (original, retry) = original_and_retry(&runs);
  assert_eq!([original.backend.as_deref(), retry.backend.as_deref()], [Some(OWN), Some(DEFAULT)]);
  assert_eq!(original.input_event_ids, retry.input_event_ids);
  let errors = events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?;
  assert!(errors.is_empty(), "{errors:?} {runs:?}");
  assert_eq!(lines(&stack, &session.id)?.len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn with_both_out_the_input_waits_survives_a_restart_and_runs_once() -> anyhow::Result<()> {
  wait_through_restart(event_types::USER).await?;
  wait_through_restart(event_types::SCHEDULED_TRIGGER).await
}

async fn admit_project_wake(stack: &Stack, id: &str) -> anyhow::Result<()> {
  stack
    .dispatch
    .admit_input(
      id,
      event_types::SCHEDULED_TRIGGER,
      "wait for it",
      control_events::ACTOR_SYSTEM,
      json!({"input_id":format!("project-wake:{id}:2026-11-10")}),
    )
    .await?;
  Ok(())
}

async fn wait_through_restart(kind: &str) -> anyhow::Result<()> {
  let stack = stack(&answer("own answered")).await?;
  let session = manager(&stack, OWN).await?;
  put_out(&stack, OWN, RESET)?;
  put_out(&stack, DEFAULT, "2999-01-03T03:00:00Z")?;

  if kind == event_types::USER {
    admit(&stack, &session.id, kind, "wait for it").await?;
  } else {
    admit_project_wake(&stack, &session.id).await?;
  }
  stack.dispatch.dispatch_pending(&session.id).await?;
  assert!(stack.run_records(&session.id)?.is_empty());
  assert_eq!(stack.dispatch.pending_inputs(&session.id)?.len(), 1);
  let said = lines(&stack, &session.id)?;
  assert_eq!(said.len(), 1, "{said:?}");
  assert!(said[0].contains(&format!("{OWN} and {DEFAULT} are out of quota")), "{said:?}");
  assert!(said[0].contains("runs at 2999-01-02 03:00 UTC"), "{said:?}");

  let next = Stack::start_on_home_with_auto(
    stack.home.clone(),
    options(&answer("own answered")),
    vec![DEFAULT.to_string()],
    own_pool(),
  )
  .await?;
  drop(stack);
  next.boot().await?;
  if kind == event_types::SCHEDULED_TRIGGER {
    admit_project_wake(&next, &session.id).await?;
    next.dispatch.dispatch_pending(&session.id).await?;
  }
  assert_eq!(next.dispatch.pending_inputs(&session.id)?.len(), 1);
  assert_eq!(lines(&next, &session.id)?.len(), 1, "the restart writes no second waiting line");

  next.adapter.set_quota_clock_for_test(UtcDateTime::parse(AFTER_RESET)?);
  let runs = settle(&next, &session.id, 1).await?;
  assert_eq!(backends(&runs), [OWN]);
  settle_until(|| Ok(next.dispatch.pending_inputs(&session.id)?.is_empty())).await?;
  assert_eq!(next.run_records(&session.id)?.len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_launched_run_that_must_wait_runs_its_inputs_again_at_the_recovery() -> anyhow::Result<()>
{
  let stack = stack(&spent_quota()).await?;
  let session = manager(&stack, OWN).await?;
  put_out(&stack, DEFAULT, "2999-01-03T03:00:00Z")?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  settle_until(|| Ok(stack.run_records(&session.id)?.len() == 2)).await?;

  let runs = stack.run_records(&session.id)?;
  let (original, retry) = original_and_retry(&runs);
  assert_eq!(original.input_event_ids, retry.input_event_ids);
  assert!(retry.pid.is_none(), "the retry waits: {runs:?}");
  assert!(events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?.is_empty());
  assert_eq!(lines(&stack, &session.id)?.len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_failing_default_member_leaves_one_waiting_line_that_states_the_quota()
-> anyhow::Result<()> {
  let stack = stack_with(&spent_quota(), &spent_quota()).await?;
  let session = manager(&stack, OWN).await?;
  put_out(&stack, OWN, RESET)?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  settle_until(|| Ok(stack.run_records(&session.id)?.len() == 2)).await?;

  let said = lines(&stack, &session.id)?;
  let waiting: Vec<&String> = said.iter().filter(|line| line.contains("waits")).collect();
  assert_eq!(waiting.len(), 1, "{said:?}");
  assert!(waiting[0].starts_with(&format!("{OWN} and {DEFAULT} are out of quota.")), "{said:?}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_request_both_refuse_on_policy_ends_each_input_once_and_tells_the_parent()
-> anyhow::Result<()> {
  const PARENT: &str = "parent-model";
  let mut options = options_with(&policy_refusal(), &policy_refusal());
  options.push(script_option(PARENT, &answer("noted")));
  let stack = Stack::start_with_auto(options, vec![DEFAULT.to_string()], own_pool()).await?;
  stack.write_access_key()?;
  let parent = manager(&stack, PARENT).await?;
  let session = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "refused-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Refused child".to_string()),
        backend: Some(OWN.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let notices = || -> anyhow::Result<usize> {
    Ok(events_of(&stack, &parent.id, event_types::AGENT_MESSAGE)?.len())
  };

  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  settle_until(|| Ok(notices()? == 1)).await?;
  stack.adapter.set_quota_clock_for_test(UtcDateTime::parse(AFTER_RESET)?);
  stack.dispatch.dispatch_pending(&session.id).await?;

  let runs = settle(&stack, &session.id, 2).await?;
  assert_eq!(runs.len(), 2, "{runs:?}");
  let (original, retry) = original_and_retry(&runs);
  assert_eq!([original.backend.as_deref(), retry.backend.as_deref()], [Some(OWN), Some(DEFAULT)]);
  assert!(stack.dispatch.pending_inputs(&session.id)?.is_empty());
  assert_eq!(events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?.len(), 1);
  assert_eq!(notices()?, 1);

  // A later input is tried on each backend again.
  admit(&stack, &session.id, event_types::USER, "another request").await?;
  settle_until(|| Ok(notices()? == 2)).await?;
  assert_eq!(settle(&stack, &session.id, 4).await?.len(), 4);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_policy_refusal_the_default_pool_answers_posts_no_error() -> anyhow::Result<()> {
  let stack = stack(&policy_refusal()).await?;
  let session = manager(&stack, OWN).await?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  let runs = settle(&stack, &session.id, 2).await?;

  assert_eq!(runs.len(), 2);
  let (original, retry) = original_and_retry(&runs);
  assert_eq!([original.backend.as_deref(), retry.backend.as_deref()], [Some(OWN), Some(DEFAULT)]);
  assert!(stack.dispatch.pending_inputs(&session.id)?.is_empty());
  assert!(events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?.is_empty());
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_policy_refusal_waits_for_the_default_pool_and_leaves_the_refusing_model()
-> anyhow::Result<()> {
  let stack = stack(&policy_refusal()).await?;
  let session = manager(&stack, OWN).await?;
  put_out(&stack, DEFAULT, RESET)?;
  admit(&stack, &session.id, event_types::USER, "fix it").await?;
  settle_until(|| Ok(!lines(&stack, &session.id)?.is_empty())).await?;
  let said = lines(&stack, &session.id)?;
  assert!(said[0].contains("request refused on policy"), "{said:?}");
  assert!(said[0].contains("runs at 2999-01-02 03:00 UTC"), "{said:?}");

  // The refusing model's own cooldown has passed by now too.
  stack.adapter.set_quota_clock_for_test(UtcDateTime::parse(AFTER_RESET)?);
  let runs = settle(&stack, &session.id, 2).await?;
  settle_until(|| Ok(stack.dispatch.pending_inputs(&session.id)?.is_empty())).await?;
  assert_eq!(runs.len(), 2);
  let (original, retry) = original_and_retry(&runs);
  assert_eq!([original.backend.as_deref(), retry.backend.as_deref()], [Some(OWN), Some(DEFAULT)]);
  assert!(events_of(&stack, &session.id, event_types::ASSISTANT_ERROR)?.is_empty());
  Ok(())
}
