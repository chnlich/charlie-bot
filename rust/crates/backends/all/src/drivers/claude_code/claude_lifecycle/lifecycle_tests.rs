mod account_session_tests {
  include!("account_session_tests.rs");
}

mod relay_regressions {
  include!("relay_regressions.rs");
}

mod resumed_turn_tests {

  include!("resumed_turn_tests.rs");
}

mod live_round_tests {
  include!("live_round_tests.rs");
}

use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::backend::Env;
use futures_util::future::BoxFuture;
use std::fs;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use time::OffsetDateTime;
use tokio::sync::Notify;

use charliebot_agents::quota_ledger::DEFAULT_COOLDOWN;
use charliebot_services::account_usage::ALL_MODELS;
use charliebot_services::backend::{
  ContextStateFn, EmitFn, LaunchArgs, RecordAccountFn, RunningTurnsFn,
};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, UtcDateTime};
use charliebot_store::run_records::RunKind;
use serde_json::json;

use super::*;
use crate::drivers::claude_code::claude_idle_compaction;
use crate::drivers::claude_code::claude_idle_compaction::IdleCompaction;
use crate::drivers::claude_code::claude_idle_run::RunFn;
use crate::drivers::claude_code::claude_pool::{self, Placement};
use crate::drivers::claude_code::login_windows::account_bucket;
use crate::drivers::claude_code::test_support::default_backend;
use crate::drivers::claude_code::test_support::{PoolFixture, pool_fixture};
use crate::drivers::claude_code::token_renewal::CliRenewal;
use crate::drivers::claude_code::{event_types, turn_contribution};

/// The owners of a Claude home whose logins are `accounts`, over the `fable` option.
fn owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
  pool_fixture(home, &crate::drivers::claude_code::test_support::claude_config(accounts)).unwrap()
}

/// The lifecycle over the fixture's observation state, bound to its pool the way the startup step binds it.
fn bound(fixture: &PoolFixture) -> ClaudeCodeLifecycle {
  let lifecycle = ClaudeCodeLifecycle::with_state(Arc::clone(&fixture.state));
  lifecycle.bind_pool(Arc::clone(&fixture.pool)).unwrap();
  lifecycle
}

/// The placement of `account` for `ctx`: the login with the reservation a placement takes on it.
fn placed(fixture: &PoolFixture, ctx: &LaunchContext, account: ClaudeAccount) -> Placement {
  let slot = claude_pool::login_slot(&ctx.option, &account.label);
  let handle = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &slot,
    "placed-run",
    false,
    None,
    UtcDateTime::now(),
  )
  .unwrap();
  Placement { account, handle, skipped: Vec::new() }
}

/// The option of the fixture's first backend option.
fn option_of(fixture: &PoolFixture) -> BackendOption {
  fixture.cfg.backends.options[0].clone()
}

/// Observes a rate-limit event for `label` and holds the login out as that event's rejection does, in the pool's ledger.
fn reject(fixture: &PoolFixture, label: &str, info: &Value) {
  let now = UtcDateTime::now();
  claude_accounts::observe_rate_limit(&fixture.state, label, info, Some(now));
  let option = option_of(fixture);
  if let Some(rejection) = claude_accounts::rejection_of(info, Some(&option.model)) {
    claude_pool::record_rejection(
      &fixture.pool,
      &fixture.cfg,
      &option,
      label,
      &rejection,
      "rejected",
      now,
    )
    .unwrap();
  }
}

/// The five-hour share that the live reservations hold on `label`, as the pool's reservation table reads it now.
fn reserved_share(fixture: &PoolFixture, label: &str) -> f64 {
  fixture
    .pool
    .reservations()
    .reserved_headroom(&account_bucket(label, ALL_MODELS), UtcDateTime::now())
}

#[test]
fn a_recovered_claude_run_reattaches_its_reservation_to_its_login() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account");
  account_credentials(&account_dir);
  let fixture = owners(&root.path().join("home"), &[("current", &account_dir)]);
  let now = UtcDateTime::parse("2026-12-04T03:00:00Z").unwrap();

  let hold = claude_pool::reattach(&fixture.pool, "current", "recovered-run", true, now);

  assert_eq!(
    fixture.pool.reservations().reserved_headroom(&account_bucket("current", ALL_MODELS), now),
    charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN
  );
  assert_eq!(
    claude_pool::keyed_logins_in_use(&fixture.pool.reservations()).unwrap(),
    BTreeSet::from(["current".to_string()]),
    "a recovered keyed round keeps its login in use"
  );
  drop(hold);
  assert_eq!(reserved_share(&fixture, "current"), 0.0);
}

/// Holds `label` out of every model for a refused authentication at `now`, in the pool's ledger.
fn refuse_auth(fixture: &PoolFixture, label: &str, now: UtcDateTime) {
  claude_pool::record_auth_failure(&fixture.pool, &fixture.cfg, &option_of(fixture), label, now)
    .unwrap();
}

fn account_credentials(path: &Path) {
  fs::create_dir_all(path).unwrap();
  fs::write(
    path.join(login_dirs::CREDENTIALS_FILE),
    r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
  )
  .unwrap();
}

fn context(
  cfg: Arc<CharlieBotConfig>,
  kind: LaunchKind,
  account_label: Option<&str>,
  held_native_id: Option<&str>,
  running_turns: Option<RunningTurnsFn>,
) -> LaunchContext {
  let option = cfg.backends.options[0].clone();
  let mut metadata = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  claude_metadata::set_account(&mut metadata, account_label);
  let emit: EmitFn = Arc::new(|_| Box::pin(async { Ok(()) }));
  let session_meta = Arc::new(Mutex::new(metadata));
  let record_account: RecordAccountFn = Arc::new(|_| Box::pin(async { Ok(()) }));
  let context_state: ContextStateFn = Arc::new(|| Box::pin(async { Ok((None, None)) }));
  LaunchContext {
    cfg,
    option,
    session_meta,
    kind,
    run_kind: match kind {
      LaunchKind::Turn => RunKind::ManagerTurn,
      LaunchKind::Task => RunKind::Work,
    },
    cwd: PathBuf::from("/synthetic/cwd"),
    base_env: Arc::new(Env::new()),
    held_native_id: held_native_id.map(str::to_string),
    preassigned_native_id: Some("task-session".to_string()),
    emit,
    record_account,
    context_state,
    running_turns,
    run_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
    can_delegate: false,
    resumed: false,
  }
}

#[tokio::test]
async fn a_turn_runs_on_its_option_login_and_moves_the_newest_transcript_there() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let account_a = root.path().join("account-a");
  let account_b = root.path().join("account-b");
  account_credentials(&account_a);
  account_credentials(&account_b);
  let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let transcript_a = account_a.join("projects/cwd/session-id.jsonl");
  let transcript_b = account_b.join("projects/cwd/session-id.jsonl");
  let older = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
  let newer = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
  write_copy(&transcript_a, "old lineage row\n", older);
  write_copy(&transcript_b, "new fork row\n", newer);
  let last_request = UtcDateTime::now();
  let running_turns: RunningTurnsFn = Arc::new(Vec::new);
  let mut ctx = context(cfg, LaunchKind::Turn, None, Some("session-id"), Some(running_turns));
  ctx.context_state = Arc::new(move || Box::pin(async move { Ok((None, Some(last_request))) }));
  let lifecycle = bound(&fixture);
  let launch = lifecycle.place(&ctx).await.unwrap();
  assert_eq!(launch.account_label.as_deref(), Some("a"));
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("a"));
  assert_eq!(fs::read_to_string(&transcript_a).unwrap(), "new fork row\n");
}

fn write_copy(path: &Path, text: &str, modified: SystemTime) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, text).unwrap();
  File::options().write(true).open(path).unwrap().set_modified(modified).unwrap();
}

/// Pool order names login "a" first, and its copy is the older one. Login "b" holds the newer copy.
fn split_copies(root: &Path) -> (PoolFixture, PathBuf, PathBuf) {
  let account_a = root.join("account-a");
  let account_b = root.join("account-b");
  account_credentials(&account_a);
  account_credentials(&account_b);
  let fixture = owners(&root.join("home"), &[("a", &account_a), ("b", &account_b)]);
  let older = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
  let newer = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
  write_copy(&account_a.join("projects/cwd/session-id.jsonl"), "old lineage row\n", older);
  write_copy(&account_b.join("projects/cwd/session-id.jsonl"), "new fork row\n", newer);
  (fixture, account_a, account_b)
}

/// A held task runs on its option's login. The conversation's newest copy is on login "b", so the transcript moves to
/// "a" and the run resumes it there.
#[tokio::test]
async fn a_held_task_runs_on_its_option_login_and_moves_the_newest_transcript_there() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, account_a, _account_b) = split_copies(root.path());
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg, LaunchKind::Task, None, Some("session-id"), None);
  let launch = bound(&fixture).place(&ctx).await.unwrap();
  assert_eq!(launch.account_label.as_deref(), Some("a"));
  assert_eq!(launch.resume_id.as_deref(), Some("session-id"));
  assert_eq!(
    fs::read_to_string(account_a.join("projects/cwd/session-id.jsonl")).unwrap(),
    "new fork row\n"
  );
}

/// The turn resume's holder lookup takes the newest copy too, and records that login on the session.
#[tokio::test]
async fn the_resume_fallback_takes_the_login_with_the_newest_copy() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, _account_a, _account_b) = split_copies(root.path());
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg, LaunchKind::Turn, None, Some("session-id"), None);
  let resume = bound(&fixture).pooled_resume_id(&ctx).await.unwrap();
  assert_eq!(resume.as_deref(), Some("session-id"));
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("b"));
}

/// A relay copies the transcript and keeps its modification time. When the destination login then appends to its
/// copy, that copy is the newest, and the next resume reads it.
#[tokio::test]
async fn a_relayed_copy_that_the_destination_appends_to_is_the_one_resumed() {
  use std::io::Write;
  let root = tempfile::tempdir().unwrap();
  let account_a = root.path().join("account-a");
  let account_b = root.path().join("account-b");
  account_credentials(&account_a);
  account_credentials(&account_b);
  let fixture = owners(&root.path().join("home"), &[("a", &account_a), ("b", &account_b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let older = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
  write_copy(&account_a.join("projects/cwd/session-id.jsonl"), "first row\n", older);
  claude_accounts::move_transcript("session-id", &account_a, &account_b).unwrap();
  OpenOptions::new()
    .append(true)
    .open(account_b.join("projects/cwd/session-id.jsonl"))
    .unwrap()
    .write_all(b"second row\n")
    .unwrap();
  let ctx = context(cfg, LaunchKind::Task, None, Some("session-id"), None);
  let launch = bound(&fixture).place(&ctx).await.unwrap();
  assert_eq!(launch.account_label.as_deref(), Some("a"));
  assert_eq!(
    fs::read_to_string(account_a.join("projects/cwd/session-id.jsonl")).unwrap(),
    "first row\nsecond row\n"
  );
}

#[test]
fn cli_variants_and_unpooled_cc_claude_reuse_transcript_checked_flag_launches() {
  // The cc-anthropic-compatible and cc-openai-compatible registrations share ClaudeCliLifecycle.
  let root = tempfile::tempdir().unwrap();
  let fixture = owners(&root.path().join("home"), &[]);
  let cfg = Arc::clone(&fixture.cfg);
  let cc_session_id = "synthetic-cc-session";
  let ctx =
    context(cfg.clone(), LaunchKind::Turn, None, Some(cc_session_id), Some(Arc::new(Vec::new)));
  let config_dir = root.path().join("claude-default");
  let cli = ClaudeCliLifecycle;
  let claude = bound(&fixture);
  let missing = cli.checked_resume_id_for(&ctx, &config_dir).unwrap();
  let missing_launch = cli.launch(&ctx, missing).unwrap();
  assert_eq!(missing_launch.resume_id, None);
  let cc_missing = claude.no_pool.checked_resume_id_for(&ctx, &config_dir).unwrap();
  let cc_missing_launch = claude.no_pool.launch(&ctx, cc_missing).unwrap();
  assert_eq!(cc_missing_launch.resume_id, None);

  let transcript =
    config_dir.join("projects/synthetic-project").join(format!("{cc_session_id}.jsonl"));
  fs::create_dir_all(transcript.parent().unwrap()).unwrap();
  fs::write(&transcript, "synthetic transcript\n").unwrap();
  let present = cli.checked_resume_id_for(&ctx, &config_dir).unwrap();
  assert_eq!(present.as_deref(), Some(cc_session_id));
  let cli_launch = cli.launch(&ctx, present.clone()).unwrap();

  let cc_resume = claude.no_pool.checked_resume_id_for(&ctx, &config_dir).unwrap();
  assert_eq!(cc_resume.as_deref(), Some(cc_session_id));
  let claude_launch = claude.no_pool.launch(&ctx, cc_resume).unwrap();
  let expected = json!({
    "extra_flags": [EXCLUDE_DYNAMIC_SECTIONS_FLAG],
    "run_kind": "manager_turn",
    "midturn_delivery": true,
    "midturn_run_id": "11111111-2222-3333-4444-555555555555",
    "run_id": "11111111-2222-3333-4444-555555555555",
    "can_delegate": false,
  });

  let fresh_ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
  let fresh = cli.checked_resume_id_for(&fresh_ctx, &config_dir).unwrap();
  let fresh_launch = cli.launch(&fresh_ctx, fresh).unwrap();
  for launch in [&missing_launch, &cc_missing_launch, &cli_launch, &fresh_launch, &claude_launch] {
    assert_eq!(json!(launch.backend_kwargs), expected);
    assert_eq!(launch.account_label, None);
  }
  assert_eq!(cli_launch.resume_id.as_deref(), Some(cc_session_id));
  assert_eq!(claude_launch.resume_id.as_deref(), Some(cc_session_id));
  assert!(claude.watch(&ctx, &claude_launch).is_none());
}

#[tokio::test]
async fn pooled_tasks_carry_no_running_turn_callback() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let account_dir = root.path().join("account");
  account_credentials(&account_dir);
  let fixture = owners(&home, &[("a", &account_dir)]);
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg, LaunchKind::Task, None, None, None);
  let launch = bound(&fixture).place(&ctx).await.unwrap();
  assert!(ctx.running_turns.is_none());
  assert_eq!(launch.backend_kwargs["claude_session_id"], "task-session");
  assert_eq!(launch.account_label.as_deref(), Some("a"));
}

/// The task of a run keyed to an improve host.
fn keyed_task() -> TaskSpec {
  TaskSpec {
    goal: String::new(),
    repo_path: None,
    base_branch: None,
    task_type: None,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: Some("remote-test-host".to_string()),
    needs_images: false,
    force_push_branch: None,
  }
}

/// A task context keyed to an improve host, so its launch picks a login with enough access-token life.
fn keyed_task_context(cfg: Arc<CharlieBotConfig>) -> LaunchContext {
  let ctx = context(cfg, LaunchKind::Task, None, None, None);
  ctx.session_meta.lock().unwrap().task = Some(keyed_task());
  ctx
}

/// Credentials whose access token expires at `expires_at_ms`, in the milliseconds the Claude CLI writes.
fn token_credentials(path: &Path, expires_at_ms: i64) {
  fs::create_dir_all(path).unwrap();
  fs::write(
    path.join(login_dirs::CREDENTIALS_FILE),
    json!({"claudeAiOauth": {"accessToken": "synthetic", "expiresAt": expires_at_ms}}).to_string(),
  )
  .unwrap();
}

/// A rate-limit event that rejects a login's whole window until `resets_at`, in unix seconds.
fn rejection(resets_at: i64) -> Value {
  json!({
    "unifiedWindows": {"five_hour": {"utilization": 1.0}},
    "status": "rejected",
    "resetsAt": resets_at as f64
  })
}

/// The `HH:MM` UTC clock of a unix time, as a refusal states a time.
fn clock_of(unix_seconds: i64) -> String {
  let at = OffsetDateTime::from_unix_timestamp(unix_seconds).unwrap();
  format!("{:02}:{:02}", at.hour(), at.minute())
}

#[tokio::test]
async fn a_keyed_task_with_only_short_logins_is_refused_as_token_short() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
  token_credentials(&short_a, expires_at * 1000);
  token_credentials(&short_b, expires_at * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let cfg = Arc::clone(&fixture.cfg);

  let refusal = match bound(&fixture).place(&keyed_task_context(cfg)).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the task started without a login that has enough token life"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert!(
    refusal.failure.availability_reason().is_none(),
    "a token shortage records no member out"
  );
  assert!(
    refusal.message.contains("no login of the pool has"),
    "the refusal does not name the token-life condition"
  );
  assert!(
    fixture
      .pool
      .ledger()
      .active(&QuotaBucketKey::Option { option_id: option_of(&fixture).id }, UtcDateTime::now())
      .unwrap()
      .is_none(),
    "short token life leaves the option out of the ledger"
  );
  for label in ["short-a", "short-b"] {
    assert!(
      refusal.message.contains(label),
      "the refusal does not name the excluded login {label}"
    );
    assert!(
      fixture
        .pool
        .ledger()
        .active(&account_bucket(label, ALL_MODELS), UtcDateTime::now())
        .unwrap()
        .is_none(),
      "short token life leaves {label} out of the ledger"
    );
  }
  assert!(
    refusal.message.contains(&clock_of(expires_at)),
    "the refusal does not state the token's expiry"
  );
  assert!(
    !refusal.message.contains("quota"),
    "a refusal without a spent quota names no quota reset"
  );
}

#[tokio::test]
async fn a_keyed_task_with_only_short_logins_stays_token_short_when_a_short_login_also_hit_quota() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let now = UtcDateTime::now().into_inner().unix_timestamp();
  let short_expiry = now + 3600;
  token_credentials(&short_a, short_expiry * 1000);
  token_credentials(&short_b, short_expiry * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let short_a_reset = now + 7200;
  reject(&fixture, "short-a", &rejection(short_a_reset));
  let lifecycle = bound(&fixture);

  let refusal = match lifecycle.place(&keyed_task_context(cfg)).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the task started without a login that has enough token life"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert_eq!(refusal.resets_at, None);
  assert!(
    !refusal.message.contains("quota"),
    "token life alone excluded every login: {}",
    refusal.message
  );
  assert!(!refusal.message.contains(&clock_of(short_a_reset)), "{}", refusal.message);
}

#[tokio::test]
async fn a_keyed_task_held_out_by_a_spent_quota_alone_names_no_token_life() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let account = root.path().join("account");
  long_lived_credentials(&account);
  let fixture = owners(&home, &[("only", &account)]);
  let cfg = Arc::clone(&fixture.cfg);
  let now = UtcDateTime::now().into_inner().unix_timestamp();
  reject(&fixture, "only", &rejection(now + 7200));
  let lifecycle = bound(&fixture);

  let refusal = match lifecycle.place(&keyed_task_context(cfg)).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the task started on a login that a quota rejection holds out"),
  };

  assert_eq!(refusal.failure, MemberFailure::Quota);
  assert_eq!(refusal.resets_at.map(|at| at.into_inner().unix_timestamp()), Some(now + 7200));
  assert!(
    refusal.message.contains(&clock_of(now + 7200)),
    "the refusal does not state the quota reset"
  );
  assert!(
    !refusal.message.contains("access-token life"),
    "no login is short, so token life is not named"
  );
}

/// Credentials whose access token lives longer than a keyed round needs.
fn long_lived_credentials(path: &Path) {
  fs::create_dir_all(path).unwrap();
  let expires_at_ms = (UtcDateTime::now().into_inner().unix_timestamp() + 86_400) * 1000;
  fs::write(
    path.join(login_dirs::CREDENTIALS_FILE),
    json!({"claudeAiOauth": {"accessToken": "synthetic", "expiresAt": expires_at_ms}}).to_string(),
  )
  .unwrap();
}

#[tokio::test]
async fn a_keyed_task_keeps_its_held_conversation_on_the_pooled_path() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let account_a = root.path().join("account-a");
  let account_b = root.path().join("account-b");
  long_lived_credentials(&account_a);
  long_lived_credentials(&account_b);
  let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let held = "held-conversation";

  // An unkeyed run searches the local logins for the transcript, finds none, and refuses the task.
  let unkeyed = context(cfg.clone(), LaunchKind::Task, None, Some(held), None);
  let refusal = match bound(&fixture).place(&unkeyed).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the unkeyed task resumed a conversation that no local login holds"),
  };
  assert!(refusal.message.contains("has no transcript on any pool login"), "{}", refusal.message);

  // A keyed run keeps the id: its transcript is on the improve host, and the run forwards a chosen login's token.
  let keyed = context(cfg, LaunchKind::Task, None, Some(held), None);
  keyed.session_meta.lock().unwrap().task = Some(keyed_task());
  let launch = bound(&fixture).place(&keyed).await.unwrap();
  assert_eq!(launch.resume_id.as_deref(), Some(held));
  assert!(
    launch.account_label.is_some(),
    "the keyed task picks its login by the ordinary pool choice"
  );
}

/// A task that returns to the login holding its transcript registers a handle there.
#[tokio::test]
async fn a_task_returning_to_its_transcript_holder_holds_a_handle() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let account_a = root.path().join("account-a");
  let account_b = root.path().join("account-b");
  account_credentials(&account_a);
  account_credentials(&account_b);
  let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let lifecycle = bound(&fixture);
  let transcript = account_a.join("projects/cwd/held-session.jsonl");
  fs::create_dir_all(transcript.parent().unwrap()).unwrap();
  fs::write(&transcript, "held transcript\n").unwrap();

  let ctx = context(cfg, LaunchKind::Task, None, Some("held-session"), None);
  let launch = lifecycle.place(&ctx).await.unwrap();
  assert_eq!(launch.account_label.as_deref(), Some("a"));
  assert!(reserved_share(&fixture, "a") > 0.0, "the task holds a handle on the transcript holder");
}

#[test]
fn a_keyed_run_keeps_its_held_conversation_on_the_plain_path() {
  let root = tempfile::tempdir().unwrap();
  let fixture = owners(&root.path().join("home"), &[]);
  let cfg = Arc::clone(&fixture.cfg);
  let config_dir = root.path().join("claude-default");
  let held = "held-conversation";
  let ctx = context(cfg, LaunchKind::Task, None, Some(held), None);

  // An unkeyed run drops the id that no local login holds, and logs `master_cc_resume_transcript_missing`.
  assert_eq!(ClaudeCliLifecycle.checked_resume_id_for(&ctx, &config_dir).unwrap(), None);

  // A keyed run keeps the id: its transcript is on the improve host, so no local search decides.
  ctx.session_meta.lock().unwrap().task = Some(keyed_task());
  assert_eq!(
    ClaudeCliLifecycle.checked_resume_id_for(&ctx, &config_dir).unwrap().as_deref(),
    Some(held)
  );
}

/// A pool of the login a round starts on, `current`, and a login `fresh` with no reading yet.
fn current_and_fresh(root: &Path) -> (PoolFixture, PathBuf) {
  let current = root.join("current");
  let fresh = root.join("fresh");
  account_credentials(&current);
  account_credentials(&fresh);
  (owners(&root.join("home"), &[("current", &current), ("fresh", &fresh)]), current)
}

/// The launch of the pool's `current` login from a task context, keyed to an improve host when `keyed` is set.
fn current_launch(
  lifecycle: &ClaudeCodeLifecycle,
  fixture: &PoolFixture,
  current: &Path,
  keyed: bool,
) -> (LaunchContext, Launch) {
  let ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Task, None, None, None);
  if keyed {
    ctx.session_meta.lock().unwrap().task = Some(keyed_task());
  }
  let account =
    ClaudeAccount { label: "current".to_string(), config_dir: current.display().to_string() };
  let launch = lifecycle
    .pooled_launch(&ctx, placed(fixture, &ctx, account), None, None, 0, HashSet::new())
    .unwrap();
  (ctx, launch)
}

/// A rate-limit event for the round's login: a window at `utilization`, resetting in 2030.
fn rate_limit(status: &str, utilization: f64) -> Value {
  let reset =
    UtcDateTime::parse("2030-01-01T00:00:00Z").unwrap().into_inner().unix_timestamp() as f64;
  json!({
    "type": "rate_limit_event",
    "rate_limit_info": {
      "status": status,
      "resetsAt": reset,
      "unifiedWindows": {"five_hour": {"utilization": utilization}}
    }
  })
}

fn tool_result() -> Value {
  json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}})
}

fn lost_login() -> Value {
  json!({
    "type": "assistant",
    "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "Failed to authenticate"}]},
    "error": "authentication_failed",
    "is_api_error_message": true,
    "api_error_status": 401
  })
}

#[tokio::test]
async fn a_keyed_round_at_the_warning_line_is_not_relayed() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, current) = current_and_fresh(root.path());
  let state = Arc::clone(&fixture.state);
  claude_accounts::observe_rate_limit(
    &state,
    "fresh",
    &json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}}),
    None,
  );
  let lifecycle = bound(&fixture);
  let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, true);
  let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

  assert!(
    !watch.observe(&rate_limit("allowed_warning", 0.97)),
    "the keyed watch arms no warning relay"
  );
  assert!(!watch.observe(&tool_result()), "the keyed round is not stopped at its next tool result");
  assert!(!watch.wants_next(0, ""), "the keyed round starts no relay after it exits");
  let reading = claude_accounts::latest_reading(&state, "current", None, None)
    .expect("the watch records the reading");
  assert_eq!(reading.utilization, 0.97);
}

#[tokio::test]
async fn a_warning_relay_stays_on_its_login_when_its_option_has_no_other_login() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, current) = current_and_fresh(root.path());
  let lifecycle = bound(&fixture);
  let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, false);
  let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

  assert!(!watch.observe(&rate_limit("allowed_warning", 0.97)));
  assert!(
    !watch.observe(&tool_result()),
    "a warning relay has no other login of the option to move to"
  );
  assert!(!watch.wants_next(1, ""));
}

#[tokio::test]
async fn a_keyed_round_rejected_on_quota_ends_with_the_pool_reset() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, current) = current_and_fresh(root.path());
  let lifecycle = bound(&fixture);
  let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, true);
  let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

  assert!(!watch.observe(&rate_limit("rejected", 1.0)));
  assert!(watch.wants_next(1, ""));
  let refusal = match lifecycle.next_launch(&ctx, &launch, None).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the keyed round relayed after its login was rejected on quota"),
  };

  assert_eq!(refusal.failure, MemberFailure::Quota);
  assert_eq!(
    refusal.resets_at.map(|value| value.to_str()).as_deref(),
    Some("2030-01-01T00:00:00Z")
  );
  assert!(refusal.failure.fails_over(), "the pool moves the round to its next member");
}

#[tokio::test]
async fn a_keyed_round_whose_login_is_lost_ends_as_a_token_shortage() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, _current) = current_and_fresh(root.path());
  let lifecycle = bound(&fixture);
  let (ctx, launch) = current_launch(&lifecycle, &fixture, &_current, true);
  let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

  assert!(!watch.observe(&lost_login()));
  assert!(watch.wants_next(1, ""));
  let refusal = match lifecycle.next_launch(&ctx, &launch, None).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the keyed round relayed after its login was lost"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert_eq!(refusal.resets_at, None);
  assert!(refusal.failure.fails_over(), "the pool moves the round to its next member");
  assert!(!refusal.failure.records_out(), "a token shortage records no member out");
  assert!(
    fixture
      .pool
      .ledger()
      .active(&account_bucket("current", ALL_MODELS), UtcDateTime::now())
      .unwrap()
      .is_none(),
    "the forwarded copy failed, not the local login, so the login holds no cooldown"
  );
}

#[tokio::test]
async fn only_a_successful_labeled_turn_retires_old_transcript_copies() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let dirs = [root.path().join("a"), root.path().join("b"), root.path().join("c")];
  let labels = [("a", dirs[0].as_path()), ("b", dirs[1].as_path()), ("c", dirs[2].as_path())];
  let fixture = owners(&home, &labels);
  let cfg = Arc::clone(&fixture.cfg);
  for dir in &dirs {
    let path = dir.join("projects/cwd/session-id.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "synthetic transcript").unwrap();
  }
  let lifecycle = bound(&fixture);
  let successful_turn =
    context(cfg.clone(), LaunchKind::Turn, Some("a"), None, Some(Arc::new(Vec::new)));
  lifecycle.after_round(&successful_turn, Some("session-id"), true).await.unwrap();
  assert_eq!(
    dirs.iter().filter(|dir| dir.join("projects/cwd/session-id.jsonl").exists()).count(),
    2
  );

  for dir in &dirs {
    fs::write(dir.join("projects/cwd/session-id.jsonl"), "restored transcript").unwrap();
  }
  let failed_turn =
    context(cfg.clone(), LaunchKind::Turn, Some("a"), None, Some(Arc::new(Vec::new)));
  lifecycle.after_round(&failed_turn, Some("session-id"), false).await.unwrap();
  let task = context(cfg, LaunchKind::Task, Some("a"), None, None);
  lifecycle.after_round(&task, Some("session-id"), true).await.unwrap();
  assert_eq!(
    dirs.iter().filter(|dir| dir.join("projects/cwd/session-id.jsonl").exists()).count(),
    3
  );
}

#[test]
fn login_required_renderer_keeps_account_details_out_of_chat() {
  let event = json!({"type":"claude_account_login_required","account":"synthetic","config_dir":"/synthetic/login"});
  let rendered = turn_contribution::render_login_required(&event);
  assert_eq!(rendered["kind"], event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED);
  assert!(rendered["content"].as_str().is_some_and(|content| !content.is_empty()));
}

#[tokio::test]
async fn a_turn_start_cancels_the_pending_idle_timer() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  account_credentials(&account_dir);
  let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
  let session_id = "idle-turn-start";
  ctx.session_meta.lock().unwrap().id = session_id.to_string();
  let idle = IdleCompaction::shared();
  idle.arm(claude_idle_compaction::test_support::timer_input(
    session_id,
    UtcDateTime::now(),
    claude_idle_compaction::test_support::no_candidate(),
  ));
  let timer = idle.timer_abort_handle(session_id).expect("the round armed a timer");

  bound(&fixture).place(&ctx).await.unwrap();

  assert!(!idle.has_timer(session_id));
  tokio::task::yield_now().await;
  assert!(timer.is_finished(), "the pending timer is cancelled");
}

#[tokio::test]
async fn place_waits_for_a_running_idle_compaction_before_it_starts_the_turn() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  account_credentials(&account_dir);
  let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
  let session_id = "idle-turn-wait";
  ctx.session_meta.lock().unwrap().id = session_id.to_string();
  let idle = IdleCompaction::shared();
  let started = Arc::new(Notify::new());
  let release = Arc::new(Notify::new());
  let run: RunFn = {
    let started = Arc::clone(&started);
    let release = Arc::clone(&release);
    Arc::new(move || {
      let started = Arc::clone(&started);
      let release = Arc::clone(&release);
      Box::pin(async move {
        started.notify_one();
        release.notified().await;
        Ok(())
      }) as BoxFuture<'static, anyhow::Result<()>>
    })
  };
  let request = UtcDateTime::now();
  idle.arm(claude_idle_compaction::test_support::candidate_input(
    session_id,
    claude_idle_compaction::test_support::armed_facts(request, "synthetic-claude-session"),
    false,
    run,
  ));
  let compaction =
    idle.fire_at(session_id, UtcDateTime::now()).unwrap().expect("every idle condition holds");
  started.notified().await;

  let placed = tokio::spawn(async move { bound(&fixture).place(&ctx).await });
  for _ in 0..3 {
    tokio::task::yield_now().await;
  }
  assert!(!placed.is_finished(), "the turn waits for the running compaction");

  release.notify_one();
  placed.await.unwrap().unwrap();
  assert!(compaction.is_finished(), "the turn starts after the compaction ends");
  compaction.await.unwrap();
}

#[test]
fn pooled_relay_turn_uses_the_same_midturn_launch_arguments() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account");
  account_credentials(&account_dir);
  let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
  let cfg = Arc::clone(&fixture.cfg);
  let ctx = context(cfg.clone(), LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
  let account =
    ClaudeAccount { label: "a".to_string(), config_dir: account_dir.display().to_string() };
  let lifecycle = bound(&fixture);

  let first = lifecycle
    .pooled_launch(&ctx, placed(&fixture, &ctx, account.clone()), None, None, 0, HashSet::new())
    .unwrap();
  let relay = lifecycle
    .pooled_launch(
      &ctx,
      placed(&fixture, &ctx, account),
      None,
      Some("continue".to_string()),
      1,
      HashSet::new(),
    )
    .unwrap();

  assert_eq!(first.backend_kwargs["midturn_delivery"], json!(true));
  assert_eq!(relay.backend_kwargs["midturn_delivery"], json!(true));
  let run_id = ctx.run_id.clone().unwrap();
  assert_eq!(first.backend_kwargs["midturn_run_id"], json!(run_id));
  assert_eq!(relay.backend_kwargs["midturn_run_id"], json!(run_id));
}

/// A worker's work run takes the stream-json input path a manager turn takes, and its review run keeps the plain-text
/// stdin path.
#[test]
fn a_worker_work_run_takes_the_live_input_path_and_a_review_run_does_not() {
  let root = tempfile::tempdir().unwrap();
  let fixture = owners(&root.path().join("home"), &[]);
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Task, None, None, None);
  *ctx.session_meta.lock().expect("launch metadata mutex is not poisoned") =
    SessionMetadata::new("worker", "Worker", TaskProfile::Worker);
  let run_id = ctx.run_id.clone().unwrap();

  let work = launch_kwargs(&ctx, true).unwrap();
  assert_eq!(work["midturn_delivery"], json!(true));
  assert_eq!(work["midturn_run_id"], json!(run_id));

  ctx.run_kind = RunKind::Review;
  let review = launch_kwargs(&ctx, true).unwrap();
  assert!(!review.contains_key("midturn_delivery"), "{review:?}");
  assert!(!review.contains_key("midturn_run_id"), "{review:?}");
}

/// A thread turn takes the stream-json input path a web turn takes, so a message sent during the turn reaches it.
#[tokio::test]
async fn thread_turn_takes_the_stream_json_input_path_like_a_web_turn() {
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  charliebot_services::thread_origin::register_origin_field("discord", "discord_origin");
  charliebot_services::thread_origin::register_origin_field("feishu", "feishu_origin");
  for (field, origin) in [
    ("slack_origin", json!({"team_id": "T", "channel_id": "C", "thread_ts": "1.0"})),
    ("discord_origin", json!({"guild_id": "G", "parent_channel_id": "C", "thread_id": "1"})),
    ("feishu_origin", json!({"tenant_key": "T", "chat_id": "oc_1", "root_id": "om_1"})),
  ] {
    let root = tempfile::tempdir().unwrap();
    let fixture = owners(&root.path().join("home"), &[]);
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg.clone(), LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
    let mut meta = SessionMetadata::new("s1", "thread", TaskProfile::Manager);
    meta.extra.insert(field.to_string(), origin);
    *ctx.session_meta.lock().expect("launch metadata mutex is not poisoned") = meta.clone();
    let lifecycle = bound(&fixture);

    let launch = lifecycle.place(&ctx).await.unwrap();
    assert_eq!(
      launch.backend_kwargs["midturn_delivery"],
      json!(true),
      "{field}: the thread turn is gated"
    );
    assert_eq!(
      launch.backend_kwargs["midturn_run_id"],
      json!(ctx.run_id.clone().unwrap()),
      "{field}"
    );
    let backend = default_backend(LaunchArgs {
      cgroup_session_id: Some(meta.id.clone()),
      backend_kwargs: launch.backend_kwargs.clone(),
      ..Default::default()
    });
    let command = backend.build_command("prompt").unwrap();
    assert!(command.iter().any(|value| value == "--input-format"), "{field}: {command:?}");
    assert!(command.iter().any(|value| value == "--replay-user-messages"), "{field}: {command:?}");
  }
}

/// A worker whose pool has no usable login refuses the launch as an access refusal, and names the earliest
/// authentication-failure disable end rather than a quota reset.
#[tokio::test]
async fn a_task_with_no_usable_login_carries_the_refusal_and_the_earliest_recovery() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let a = root.path().join("a");
  let b = root.path().join("b");
  account_credentials(&a);
  account_credentials(&b);
  let fixture = owners(&home, &[("a", &a), ("b", &b)]);
  let cfg = Arc::clone(&fixture.cfg);
  let failed = UtcDateTime::now();
  refuse_auth(&fixture, "a", failed);
  let lifecycle = bound(&fixture);
  let ctx = context(cfg, LaunchKind::Task, None, None, None);

  let refused = match lifecycle.place(&ctx).await {
    Err(refused) => refused,
    Ok(_) => panic!("no login can take the run"),
  };

  assert_eq!(refused.failure, MemberFailure::AccessRefused);
  assert_eq!(refused.resets_at, Some(UtcDateTime::from(failed.into_inner() + DEFAULT_COOLDOWN)));
}
