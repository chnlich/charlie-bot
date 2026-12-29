//! Account placement and transcript adoption for Claude manager turns.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use super::claude_accounts::ClaudeAccountState;
use super::claude_pool::{self, PlaceRequest, Placement};
use super::{claude_accounts, claude_compaction, claude_metadata, claude_relay, options};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_reservation::relay_hold_key;
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::{SwitchMode, log_switch};
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::backend_types;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::backend::{
  LaunchContext, LaunchKind, LaunchRefused, LoginRecord, MemberFailure, RunningTurnsFn,
};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

pub const GUARD_REFUSED_NEWER_TRANSCRIPT: &str = "guard_refused_newer_transcript";

fn read_running_turns(callback: Option<&RunningTurnsFn>) -> anyhow::Result<Vec<SessionMetadata>> {
  let callback = callback.ok_or_else(|| {
    anyhow::anyhow!("LaunchContext.running_turns is required for a pooled manager turn")
  })?;
  Ok(callback())
}

fn session_metadata(ctx: &LaunchContext) -> SessionMetadata {
  ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").clone()
}

async fn compact_session_transcript(
  ctx: &LaunchContext,
  session_id: &str,
  account: &ClaudeAccount,
  trigger: &str,
  context_tokens: Option<i64>,
) -> anyhow::Result<bool> {
  let owner_session_id = session_metadata(ctx).id;
  let context_window = options::context_window(&ctx.option.type_fields, backend_types::CC_CLAUDE)
    .map_err(anyhow::Error::msg)?;
  claude_compaction::compact_with_sonnet(
    session_id,
    &ctx.cwd,
    Path::new(&account.config_dir),
    &ctx.base_env,
    context_tokens,
    &ctx.emit,
    &ctx.cfg,
    &owner_session_id,
    &account.label,
    trigger,
    claude_compaction::CLAUDE_COMPACTION_TIMEOUT,
    ctx.run_kind,
    context_window,
  )
  .await
}

/// Copies the transcript of `session_id` from one login to another on the blocking pool.
async fn move_transcript_copy(
  session_id: &str,
  from: &ClaudeAccount,
  to: &ClaudeAccount,
) -> anyhow::Result<()> {
  let session_id = session_id.to_string();
  let from_dir = from.config_dir.clone();
  let to_dir = to.config_dir.clone();
  claude_accounts::on_blocking_pool(move || {
    claude_accounts::move_transcript(&session_id, Path::new(&from_dir), Path::new(&to_dir))?;
    Ok(())
  })
  .await
}

/// Moves a conversation's transcript from the login that holds it to the login a run is placed on, so the run resumes
/// the conversation there. A placed login that already holds a newer copy refuses the move, and that copy is adopted.
pub async fn move_transcript_to_login(
  ctx: &LaunchContext,
  session_id: &str,
  previous: &ClaudeAccount,
  chosen: &ClaudeAccount,
) -> Result<(), LaunchRefused> {
  match move_transcript_copy(session_id, previous, chosen).await {
    Ok(_) => Ok(()),
    Err(error) if claude_accounts::is_newer_transcript_refusal(&error) => adopt_transcript_holder(
      ctx,
      Some(session_id),
      chosen,
      Some(&previous.label),
      GUARD_REFUSED_NEWER_TRANSCRIPT,
    )
    .await
    .map_err(|error| refusal(error, MemberFailure::Other, None)),
    Err(error) => Err(LaunchRefused {
      message: format!("Claude account switch failed: {error}"),
      failure: MemberFailure::Other,
      resets_at: None,
    }),
  }
}

pub async fn adopt_transcript_holder(
  ctx: &LaunchContext,
  session_id: Option<&str>,
  holder: &ClaudeAccount,
  previous_label: Option<&str>,
  reason: &str,
) -> anyhow::Result<()> {
  (ctx.record_account)(holder.label.clone()).await?;
  claude_metadata::set_account(
    &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
    Some(&holder.label),
  );
  tracing::warn!(
    target: AGENTS_LOG_TARGET,
    session = %session_metadata(ctx).id,
    cc_session_id = session_id,
    adopted = holder.label,
    previous = previous_label,
    reason,
    "master_cc_account_label_reconciled"
  );
  Ok(())
}

async fn probe_reconcile_label(
  ctx: &LaunchContext,
  session_id: Option<&str>,
) -> anyhow::Result<()> {
  let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
    return Ok(());
  };
  let meta = session_metadata(ctx);
  let label =
    claude_accounts::account_by_label(&ctx.cfg, claude_metadata::account_of(&meta).as_deref())?;
  let Some(label) = label else {
    return Ok(());
  };
  let cfg = Arc::clone(&ctx.cfg);
  let label_dir = label.config_dir.clone();
  let searched_id = session_id.to_string();
  let split_holder = claude_accounts::on_blocking_pool(move || {
    let label_copy = claude_accounts::transcript_path(Path::new(&label_dir), &searched_id)?;
    let newest = claude_accounts::newest_transcript_copy(&cfg, &searched_id)?;
    let (Some(label_copy), Some((newest_account, newest_copy))) = (label_copy, newest) else {
      return Ok(None);
    };
    if newest_copy == label_copy
      || !claude_accounts::transcript_lineage_split(&label_copy, &newest_copy)?
    {
      return Ok(None);
    }
    Ok(Some(newest_account))
  })
  .await?;
  let Some(newest_account) = split_holder else {
    return Ok(());
  };
  adopt_transcript_holder(
    ctx,
    Some(session_id),
    &newest_account,
    Some(&label.label),
    "forked_or_stale_lineage",
  )
  .await
}

pub async fn place_turn(
  state: &ClaudeAccountStateRef,
  pool: &BackendPool,
  ctx: &LaunchContext,
  resume_id: Option<&str>,
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
) -> Result<Placement, LaunchRefused> {
  let pool_choice = state.pool_choice.lock().await;
  probe_reconcile_label(ctx, resume_id)
    .await
    .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let meta = session_metadata(ctx);
  let moment = claude_accounts::now_or(now);
  let (placement, cold) = match claude_pool::choose_turn(
    pool,
    &ctx.cfg,
    state,
    &ctx.option,
    &meta,
    last_request_at,
    resume_id.is_some_and(|id| !id.is_empty()),
    &claude_accounts::run_key(ctx),
    moment,
  )
  .map_err(|error| refusal(error, MemberFailure::Other, None))?
  {
    Ok(found) => found,
    Err(exhaustion) => {
      return Err(LaunchRefused {
        message: exhaustion.message,
        failure: exhaustion.failure,
        resets_at: exhaustion.recovers_at,
      });
    }
  };
  let chosen = placement.account.clone();
  let previous_label = claude_metadata::account_of(&meta);
  let previous = claude_accounts::account_by_label(&ctx.cfg, previous_label.as_deref())
    .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let account_changed = previous.as_ref().is_none_or(|previous| previous.label != chosen.label);
  if account_changed {
    if let (Some(resume_id), Some(previous)) =
      (resume_id.filter(|id| !id.is_empty()), previous.as_ref())
    {
      move_transcript_to_login(ctx, resume_id, previous, &chosen).await?;
    }
    if let Some(previous_label) = previous_label.as_deref() {
      let reason = placement
        .skipped
        .iter()
        .find(|skip| skip.slot.account_label.as_deref() == Some(previous_label))
        .map_or("turn_start", |skip| skip.code);
      log_account_switch(
        ctx,
        previous_label,
        &chosen.label,
        &placement,
        SwitchMode::Handoff,
        reason,
      );
    }
    claude_metadata::set_account(
      &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
      Some(&chosen.label),
    );
    tracing::info!(
      target: AGENTS_LOG_TARGET,
      session = %meta.id,
      account = chosen.label,
      previous = previous.as_ref().map(|account| account.label.as_str()),
      cold_cache = cold,
      "master_cc_account_chosen"
    );
  }
  drop(pool_choice);
  if account_changed {
    (ctx.record_account)(chosen.label.clone())
      .await
      .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  }
  report_empty_credentials(state, ctx)
    .await
    .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  if resume_id.is_some_and(|id| !id.is_empty())
    && cold
    && claude_compaction::expired_cache_compaction_wanted(
      &ctx.cfg,
      Some(&ctx.option.model),
      context_tokens,
      last_request_at,
      now,
    )
    .map_err(|error| refusal(error, MemberFailure::Other, None))?
  {
    // The compaction is a process on this login too.
    state.renewal_locks.wait(&chosen.label).await;
    compact_session_transcript(
      ctx,
      resume_id.expect("resume id was checked"),
      &chosen,
      "expired_cache",
      context_tokens,
    )
    .await
    .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  }
  Ok(placement)
}

/// The login facts of a lead turn's launch on `label`: the login's latest utilization reading, and the other sessions
/// whose running turns run on that login now. It reads the running turns the launch context names and the account state
/// in memory, so it adds no disk or network read to a launch.
pub fn turn_login_record(
  state: &ClaudeAccountState,
  ctx: &LaunchContext,
  label: &str,
  now: UtcDateTime,
) -> anyhow::Result<LoginRecord> {
  let session_id = session_metadata(ctx).id;
  let running_turns = read_running_turns(ctx.running_turns.as_ref())?;
  let utilization =
    claude_accounts::latest_reading(state, label, Some(&ctx.option.model), Some(now))
      .map(|reading| reading.utilization);
  let mut holders = running_turns
    .iter()
    .filter(|metadata| metadata.id != session_id)
    .filter(|metadata| claude_metadata::account_of(metadata).as_deref() == Some(label))
    .map(|metadata| metadata.id.clone())
    .collect::<Vec<_>>();
  holders.sort();
  Ok(LoginRecord { utilization, holders })
}

async fn report_login_required(
  ctx: &LaunchContext,
  account: &ClaudeAccount,
  reason: &str,
) -> anyhow::Result<()> {
  tracing::error!(
    target: AGENTS_LOG_TARGET,
    session = %session_metadata(ctx).id,
    account = account.label,
    config_dir = account.config_dir,
    reason,
    "{}",
    event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED
  );
  (ctx.emit)(claude_relay::login_required_event(account, reason)).await
}

/// Records a refused authentication on `account` and reports the login as needing a login.
pub async fn report_login_failure(
  pool: &BackendPool,
  ctx: &LaunchContext,
  option: &BackendOption,
  account: &ClaudeAccount,
) -> anyhow::Result<()> {
  claude_pool::record_auth_failure(
    pool,
    &ctx.cfg,
    option,
    &account.label,
    claude_accounts::now_or(None),
  )?;
  report_login_required(ctx, account, claude_relay::LOGIN_REASON_AUTH_FAILED).await
}

async fn report_empty_credentials(
  state: &ClaudeAccountStateRef,
  ctx: &LaunchContext,
) -> anyhow::Result<()> {
  for account in claude_accounts::pool(&ctx.cfg)? {
    let present = claude_accounts::credentials_present(&account);
    if claude_accounts::login_notice_due(state, &account.label, !present) {
      report_login_required(ctx, &account, claude_relay::LOGIN_REASON_EMPTY_CREDENTIALS).await?;
    }
  }
  Ok(())
}

/// Moves a run off `current` to a login of its option it has not used. `used` holds the logins the run has launched on.
/// The move never picks one of them, `current` included, so each login serves a run at most once.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_relay(
  pool: &BackendPool,
  state: &ClaudeAccountStateRef,
  ctx: &LaunchContext,
  current: &ClaudeAccount,
  session_id: Option<&str>,
  reason: &str,
  used: &HashSet<String>,
  relays: usize,
) -> Result<Placement, LaunchRefused> {
  let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
    return Err(LaunchRefused {
      message: "Claude account relay impossible: the run produced no session id to resume."
        .to_string(),
      failure: MemberFailure::Other,
      resets_at: None,
    });
  };
  let pool_choice =
    if ctx.kind == LaunchKind::Turn { Some(state.pool_choice.lock().await) } else { None };
  let now = claude_accounts::now_or(None);
  let run_key = claude_accounts::run_key(ctx);
  let mut excluded =
    used.iter().map(|label| claude_pool::login_slot(&ctx.option, label)).collect::<Vec<_>>();
  excluded.push(claude_pool::login_slot(&ctx.option, &current.label));
  // A warning relay moves only to a login a reading has measured, and prefers one below the line. A rejected relay
  // takes any unused login, measured or not.
  let warning = reason == claude_relay::RELAY_WARNING;
  let request = PlaceRequest {
    excluded,
    same_option: true,
    preferred_tier: warning.then_some(Tier::Healthy),
    require_measured: warning,
    pending_hold_key: Some(relay_hold_key(&run_key)),
    ..PlaceRequest::new(&run_key, false, now)
  };
  let next = match claude_pool::place(pool, &ctx.cfg, &ctx.option, &request)
    .map_err(|error| refusal(error, MemberFailure::Other, None))?
  {
    Ok(placement) => placement,
    Err(exhaustion) => {
      return Err(LaunchRefused {
        message: exhaustion.message,
        failure: exhaustion.failure,
        resets_at: exhaustion.recovers_at,
      });
    }
  };
  let moved = move_transcript_copy(session_id, current, &next.account).await;
  match moved {
    Ok(_) => {}
    Err(error)
      if claude_accounts::is_newer_transcript_refusal(&error) && ctx.kind == LaunchKind::Turn =>
    {
      adopt_transcript_holder(
        ctx,
        Some(session_id),
        &next.account,
        Some(&current.label),
        GUARD_REFUSED_NEWER_TRANSCRIPT,
      )
      .await
      .map_err(|error| refusal(error, MemberFailure::Other, None))?;
      log_account_switch(
        ctx,
        &current.label,
        &next.account.label,
        &next,
        SwitchMode::Relay,
        reason,
      );
      return Ok(next);
    }
    Err(error) => {
      return Err(LaunchRefused {
        message: format!("Claude account relay failed: {error}"),
        failure: MemberFailure::Other,
        resets_at: None,
      });
    }
  }
  log_account_switch(ctx, &current.label, &next.account.label, &next, SwitchMode::Relay, reason);
  if ctx.kind == LaunchKind::Turn {
    claude_metadata::set_account(
      &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
      Some(&next.account.label),
    );
  }
  drop(pool_choice);
  let meta = session_metadata(ctx);
  match ctx.kind {
    LaunchKind::Turn => tracing::warn!(
      target: AGENTS_LOG_TARGET,
      session = %meta.id,
      cc_session_id = session_id,
      reason,
      from_account = current.label,
      to_account = next.account.label,
      "master_cc_account_relay"
    ),
    LaunchKind::Task => tracing::warn!(
      target: AGENTS_LOG_TARGET,
      session = %meta.id,
      reason,
      from_account = current.label,
      to_account = next.account.label,
      relays,
      "worker_account_relay"
    ),
  }
  let (context_tokens, _) =
    (ctx.context_state)().await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
  if ctx.kind == LaunchKind::Turn
    && claude_compaction::relay_compaction_wanted(&ctx.cfg, Some(&ctx.option.model), context_tokens)
      .map_err(|error| refusal(error, MemberFailure::Other, None))?
  {
    compact_session_transcript(ctx, session_id, &next.account, "relay", context_tokens)
      .await
      .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  }
  Ok(next)
}

fn log_account_switch(
  ctx: &LaunchContext,
  from: &str,
  to: &str,
  placement: &Placement,
  mode: SwitchMode,
  reason: &str,
) {
  let from = claude_pool::login_slot(&ctx.option, from);
  let to = claude_pool::login_slot(&ctx.option, to);
  log_switch(Some(&from), &to, mode, reason, &placement.skipped);
}

fn refusal(
  error: anyhow::Error,
  failure: MemberFailure,
  resets_at: Option<UtcDateTime>,
) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure, resets_at }
}

pub type ClaudeAccountStateRef = Arc<ClaudeAccountState>;

#[cfg(test)]
mod tests {

  use charliebot_agents::quota_ledger::CooldownReason;
  use charliebot_core::config::CharlieBotConfig;
  use charliebot_services::account_usage::ALL_MODELS;
  use charliebot_services::backend::{
    ContextStateFn, EmitFn, Env, RecordAccountFn, RunningTurnsFn,
  };
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::RunKind;
  use serde_json::json;
  use std::path::PathBuf;
  use std::sync::Mutex;

  use crate::drivers::claude_code::login_dirs;
  use crate::drivers::claude_code::test_support::PoolFixture;

  use super::*;

  /// The owners of a Claude home whose logins are `accounts`, over the `fable` option.
  fn owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
    crate::drivers::claude_code::test_support::pool_fixture(
      home,
      &crate::drivers::claude_code::test_support::claude_config(accounts),
    )
    .unwrap()
  }

  /// Holds `label` out of every model for an authentication refused at `now`, for the default cooldown.
  fn refuse_auth(fixture: &PoolFixture, label: &str, now: UtcDateTime) {
    let option = fixture.cfg.backends.options[0].clone();
    claude_pool::record_auth_failure(&fixture.pool, &fixture.cfg, &option, label, now).unwrap();
  }

  fn context(
    cfg: Arc<CharlieBotConfig>,
    session_id: &str,
    account_label: Option<&str>,
    held_native_id: Option<&str>,
    running_turns: RunningTurnsFn,
    record_account: RecordAccountFn,
  ) -> LaunchContext {
    let option = cfg.backends.options[0].clone();
    let mut metadata = SessionMetadata::new(session_id, "Session", TaskProfile::Manager);
    claude_metadata::set_account(&mut metadata, account_label);
    let session_meta = Arc::new(Mutex::new(metadata));
    let emit: EmitFn = Arc::new(|_| Box::pin(async { Ok(()) }));
    let context_state: ContextStateFn = Arc::new(|| Box::pin(async { Ok((None, None)) }));
    LaunchContext {
      cfg,
      option,
      session_meta,
      kind: LaunchKind::Turn,
      run_kind: RunKind::ManagerTurn,
      cwd: PathBuf::from("/synthetic/cwd"),
      base_env: Arc::new(Env::new()),
      held_native_id: held_native_id.map(str::to_string),
      preassigned_native_id: None,
      emit,
      record_account,
      context_state,
      running_turns: Some(running_turns),
      run_id: None,
      can_delegate: false,
      resumed: false,
    }
  }

  fn record_account() -> RecordAccountFn {
    Arc::new(|_| Box::pin(async { Ok(()) }))
  }

  fn account_credentials(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(
      path.join(login_dirs::CREDENTIALS_FILE),
      r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
    )
    .unwrap();
  }

  #[test]
  fn selection_rejects_a_turn_context_without_running_turns() {
    let error = read_running_turns(None).unwrap_err();
    assert!(error.to_string().contains("running_turns"));
  }

  #[test]
  fn split_transcript_tail_selects_the_newest_holder_before_placement() {
    let base = tempfile::tempdir().unwrap();
    let old = base.path().join("old/projects/p/session.jsonl");
    let newest = base.path().join("new/projects/p/session.jsonl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::create_dir_all(newest.parent().unwrap()).unwrap();
    std::fs::write(&old, "old-line\n").unwrap();
    std::fs::write(&newest, "new-line\n").unwrap();
    assert!(claude_accounts::transcript_lineage_split(&old, &newest).unwrap());
  }

  /// The option's login under its authentication-failure disable refuses the turn as an access refusal, and the
  /// refusal names that disable's end rather than a quota reset.
  #[tokio::test]
  async fn a_turn_with_no_usable_login_carries_the_refusal_and_the_earliest_recovery() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    let b = root.path().join("b");
    account_credentials(&a);
    account_credentials(&b);
    let fixture = owners(&home, &[("a", &a), ("b", &b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let state = Arc::clone(&fixture.state);
    let first = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    refuse_auth(&fixture, "a", first);
    let ctx = context(cfg, "turn", None, None, Arc::new(Vec::new), record_account());

    let refused = place_turn(&state, &fixture.pool, &ctx, None, None, None, Some(first))
      .await
      .expect_err("no login can take the turn");

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(refused.resets_at, Some(UtcDateTime::parse("2025-01-01T12:30:00Z").unwrap()));
  }

  /// A running turn of another session, on the login `label`.
  fn turn_on(session_id: &str, label: &str) -> SessionMetadata {
    let mut metadata = SessionMetadata::new(session_id, "Other", TaskProfile::Manager);
    claude_metadata::set_account(&mut metadata, Some(label));
    metadata
  }

  /// Places a warm continuation of a conversation: it resumes `conversation`, and its last request came a minute
  /// before `now`, inside the prompt cache's life.
  async fn place_warm_turn(
    fixture: &PoolFixture,
    ctx: &LaunchContext,
    now: UtcDateTime,
  ) -> Result<Placement, LaunchRefused> {
    let last_request = UtcDateTime::parse("2025-01-01T11:59:00Z").unwrap();
    place_turn(
      &fixture.state,
      &fixture.pool,
      ctx,
      Some("conversation"),
      None,
      Some(last_request),
      Some(now),
    )
    .await
  }

  #[tokio::test]
  async fn a_warm_continuation_turn_stays_on_its_login_while_another_turn_holds_it() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    account_credentials(&a);
    let fixture = owners(&home, &[("a", &a)]);
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let ctx = context(
      Arc::clone(&fixture.cfg),
      "turn",
      Some("a"),
      None,
      Arc::new(|| vec![turn_on("other", "a")]),
      record_account(),
    );

    let placed = place_warm_turn(&fixture, &ctx, now).await.unwrap();

    assert_eq!(placed.account.label, "a");
  }

  #[tokio::test]
  async fn a_warm_continuation_turn_leaves_a_login_that_a_quota_rejection_holds_out() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    account_credentials(&a);
    let fixture = owners(&home, &[("a", &a)]);
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let option = fixture.cfg.backends.options[0].clone();
    fixture
      .pool
      .selector(&fixture.cfg)
      .record_failure(
        &claude_pool::login_slot(&option, "a"),
        Some(ALL_MODELS),
        CooldownReason::QuotaError,
        "API Error: 402 Insufficient Balance",
        Some(UtcDateTime::parse("2025-01-01T14:00:00Z").unwrap()),
        now,
      )
      .unwrap();
    let ctx = context(
      Arc::clone(&fixture.cfg),
      "turn",
      Some("a"),
      None,
      Arc::new(Vec::new),
      record_account(),
    );

    let refused =
      place_warm_turn(&fixture, &ctx, now).await.expect_err("the only login is cooling down");

    assert_eq!(refused.failure, MemberFailure::Quota);
  }

  #[test]
  fn the_turn_login_record_names_the_login_reading_and_the_other_sessions_on_it() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    let b = root.path().join("b");
    account_credentials(&a);
    account_credentials(&b);
    let fixture = owners(&home, &[("a", &a), ("b", &b)]);
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    claude_accounts::observe_rate_limit(
      &fixture.state,
      "a",
      &json!({"unifiedWindows": {"five_hour": {"utilization": 0.42}}}),
      Some(now),
    );
    let running = vec![
      turn_on("other-on-a", "a"),
      turn_on("other-on-b", "b"),
      turn_on("early-on-a", "a"),
      turn_on("turn", "a"),
    ];
    let ctx = context(
      Arc::clone(&fixture.cfg),
      "turn",
      Some("a"),
      None,
      Arc::new(move || running.clone()),
      record_account(),
    );

    let record = turn_login_record(&fixture.state, &ctx, "a", now).unwrap();
    assert_eq!(
      record,
      LoginRecord {
        utilization: Some(0.42),
        holders: vec!["early-on-a".to_string(), "other-on-a".to_string()]
      }
    );

    let unread = turn_login_record(&ClaudeAccountState::new(), &ctx, "a", now).unwrap();
    assert_eq!(unread.utilization, None);
  }
}
