//! A pool member whose account state cannot be read is left out of the selection alone: the turn starts on the
//! member whose state reads, and a pool whose every member is unreadable ends the turn with the no-selectable-member
//! message that names each member and its cause.

use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_core::config::{
  BackendOption, CharlieBotConfig, PoolBilling, PoolConfig, PoolMember, PoolRule,
};
use charliebot_core::event_types;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket,
};
use charliebot_services::backend::Env;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{self, RunOutcomeKind, RunRecord};
use charliebot_tasks::test_support::recovery_support::{BACKEND_TYPE, Stack, script_option};
use serde_json::{Value, json};

type PackageRegistration = (&'static str, fn(&mut RuntimeHooks) -> Result<(), HookError>);

const MEMBER_A: &str = "member-a";
const MEMBER_B: &str = "member-b";
/// The id of the priority pool these tests' sessions run on.
const AUTO_POOL_ID: &str = "auto";

/// The bound every wait in this file uses, as the failover tests' bound.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// A scripted option billed as a subscription, the billing the pool's members have.
fn subscription(id: &str, script: &str) -> BackendOption {
  BackendOption { billing: Some(PoolBilling::Subscription), ..script_option(id, script) }
}

fn auto_set() -> PoolConfig {
  PoolConfig {
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    rule: PoolRule::Priority,
    members: vec![
      PoolMember { backend: MEMBER_A.to_string() },
      PoolMember { backend: MEMBER_B.to_string() },
    ],
    fallback: Vec::new(),
    visible: true,
  }
}

/// One scripted process that prints `events` and exits with `exit_code`.
fn scripted_process(events: &[Value], exit_code: i32) -> String {
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  format!("cat <<'CB_EVENTS'\n{lines}\nCB_EVENTS\nexit {exit_code}\n")
}

/// A script whose one run prints a successful result.
fn success_script() -> String {
  scripted_process(
    &[
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"Answered on the readable member."}]}}),
      json!({"type":"result","subtype":"success","result":"answered"}),
    ],
    0,
  )
}

/// The account provider of the one-unreadable-member test: member-a's stored usage cannot be read; member-b's reads
/// as open.
struct MemberReads;

impl AccountProvider for MemberReads {
  fn provider_id(&self) -> &'static str {
    "member_reads"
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
    if option.id == MEMBER_A {
      anyhow::bail!("the stored usage of {MEMBER_A} is not JSON");
    }
    Ok(Some(AccountUsageReading {
      sampled_at: Some(now),
      windows: Vec::new(),
      last_event_at: None,
      credentials_present: true,
      token_ttl_seconds: None,
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::default())
  }
}

/// The account provider of the every-member-unreadable test: no member's stored usage can be read.
struct AllUnreadable;

impl AccountProvider for AllUnreadable {
  fn provider_id(&self) -> &'static str {
    "all_unreadable"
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
    _now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    anyhow::bail!("the stored usage of {} is not JSON", option.id)
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::default())
  }
}

/// The usage provider of the one-unreadable-member test, registered for the test backend type.
fn register_member_reads(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.account_provider(BACKEND_TYPE, Arc::new(MemberReads))
}

/// The usage provider of the every-member-unreadable test, registered for the test backend type.
fn register_all_unreadable(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.account_provider(BACKEND_TYPE, Arc::new(AllUnreadable))
}

/// A stack whose two subscription members are `member-a` and `member-b`, each running `script`, whose account reads
/// the package `registration` installs, and whose `auto` pool lists the members in that order.
async fn pool_stack(
  script_a: &str,
  script_b: &str,
  registration: PackageRegistration,
) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_package(
    vec![subscription(MEMBER_A, script_a), subscription(MEMBER_B, script_b)],
    Vec::new(),
    registration,
  )
  .await?;
  stack.write_access_key()?;
  let mut cfg = stack.cfg.as_ref().clone();
  cfg.backends.pools.push(auto_set());
  stack.replace_config(cfg)?;
  Ok(stack)
}

/// A session on the `auto` pool. A manager's turn start moves between members; a worker's ends exhausted when no
/// member is selectable, which is the path that writes the no-selectable-member error.
async fn pool_session(
  stack: &Stack,
  request_id: &str,
  profile: TaskProfile,
) -> anyhow::Result<SessionMetadata> {
  stack.node_on(request_id, None, profile, None, AUTO_POOL_ID).await
}

/// Admit one turn's input and ask for its dispatch. `settle` observes the run the dispatch leaves either way.
async fn dispatch_turn(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  stack
    .dispatch
    .admit_input(session_id, event_types::USER, "answer the question", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(session_id).await?;
  Ok(())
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
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

/// A pool whose first member's usage cannot be read still answers: the turn runs on the second member.
#[tokio::test]
#[ignore = "integration"]
async fn a_member_whose_usage_cannot_be_read_leaves_the_turn_to_the_next_member()
-> anyhow::Result<()> {
  let stack =
    pool_stack(&success_script(), &success_script(), ("member-reads", register_member_reads))
      .await?;
  let session = pool_session(&stack, "pool-member-unreadable", TaskProfile::Manager).await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(runs.len(), 1, "the turn ran once: {runs:?}");
  let run = runs.first().expect("the turn's run");
  assert_eq!(run.backend.as_deref(), Some(MEMBER_B), "{run:?}");
  assert_eq!(stack.wait_terminal(&session.id, &run.id).await?, RunOutcomeKind::Success);
  let stored = stack.store().read_metadata_fresh(&session.id)?.expect("the session is recorded");
  assert_eq!(
    stored.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!(MEMBER_B)),
    "the session records the member that answered"
  );
  Ok(())
}

/// A pool whose every member's usage cannot be read ends a worker's turn with the no-selectable-member message,
/// which names each member and the unreadable cause.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_with_every_member_unreadable_ends_the_turn_with_the_member_causes()
-> anyhow::Result<()> {
  let stack =
    pool_stack(&success_script(), &success_script(), ("all-unreadable", register_all_unreadable))
      .await?;
  let session = pool_session(&stack, "pool-all-unreadable", TaskProfile::Worker).await?;
  dispatch_turn(&stack, &session.id).await?;
  let runs = settle(&stack, &session.id).await?;

  assert_eq!(runs.len(), 1, "the exhausted turn registers one run: {runs:?}");
  assert_eq!(stack.wait_terminal(&session.id, &runs[0].id).await?, RunOutcomeKind::Failed);
  let errors = stack
    .run_event_values(&session.id)?
    .into_iter()
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .collect::<Vec<_>>();
  assert_eq!(errors.len(), 1, "the turn ends with one error: {errors:?}");
  let content = errors[0]["content"].as_str().expect("the error carries text");
  assert!(content.contains("no selectable member"), "{content}");
  for member in [MEMBER_A, MEMBER_B] {
    assert!(content.contains(member), "{content}");
    assert!(
      content.lines().any(|line| line.contains(member) && line.contains("usage unreadable")),
      "{content}"
    );
  }
  Ok(())
}
