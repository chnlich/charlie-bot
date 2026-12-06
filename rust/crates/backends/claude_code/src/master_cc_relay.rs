//! Account placement and transcript adoption for Claude manager turns.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use super::claude_pool::{self, PlaceRequest, Placement};
use super::{claude_accounts, claude_compaction, claude_metadata, claude_relay};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::{SwitchMode, log_switch};
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_registry::backend::{LaunchContext, LaunchKind, LaunchRefused, MemberFailure, RunningTurnsFn};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

pub const GUARD_REFUSED_NEWER_TRANSCRIPT: &str = "guard_refused_newer_transcript";

fn read_running_turns(callback: Option<&RunningTurnsFn>) -> anyhow::Result<Vec<SessionMetadata>> {
  let callback =
    callback.ok_or_else(|| anyhow::anyhow!("LaunchContext.running_turns is required for a pooled manager turn"))?;
  Ok(callback())
}

fn session_metadata(ctx: &LaunchContext) -> SessionMetadata {
  ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").clone()
}

async fn compact_session_transcript(
  ctx: &LaunchContext,
  session_id: &str,
  account: &charliebot_core::accounts::ClaudeAccount,
  trigger: &str,
  context_tokens: Option<i64>,
) -> anyhow::Result<bool> {
  let owner_session_id = session_metadata(ctx).id;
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
  )
  .await
}

pub async fn adopt_transcript_holder(
  ctx: &LaunchContext,
  session_id: Option<&str>,
  holder: &charliebot_core::accounts::ClaudeAccount,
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

async fn probe_reconcile_label(ctx: &LaunchContext, session_id: Option<&str>) -> anyhow::Result<()> {
  let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
    return Ok(());
  };
  let meta = session_metadata(ctx);
  let label = claude_accounts::account_by_label(&ctx.cfg, claude_metadata::account_of(&meta).as_deref())?;
  let Some(label) = label else {
    return Ok(());
  };
  let label_copy = claude_accounts::transcript_path(Path::new(&label.config_dir), session_id)?;
  let newest = claude_accounts::newest_transcript_copy(&ctx.cfg, session_id)?;
  let (Some(label_copy), Some((newest_account, newest_copy))) = (label_copy, newest) else {
    return Ok(());
  };
  if newest_copy == label_copy || !claude_accounts::transcript_lineage_split(&label_copy, &newest_copy)? {
    return Ok(());
  }
  adopt_transcript_holder(ctx, Some(session_id), &newest_account, Some(&label.label), "forked_or_stale_lineage").await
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
  place_turn_with_hook(state, pool, ctx, resume_id, context_tokens, last_request_at, now, std::future::ready(())).await
}

#[allow(clippy::too_many_arguments)]
async fn place_turn_with_hook<F>(
  state: &ClaudeAccountStateRef,
  pool: &BackendPool,
  ctx: &LaunchContext,
  resume_id: Option<&str>,
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
  after_running_turns: F,
) -> Result<Placement, LaunchRefused>
where
  F: Future<Output = ()> + Send,
{
  let pool_choice = state.pool_choice.lock().await;
  probe_reconcile_label(ctx, resume_id).await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let running_turns =
    read_running_turns(ctx.running_turns.as_ref()).map_err(|error| refusal(error, MemberFailure::Other, None))?;
  after_running_turns.await;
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
    &running_turns,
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
    if let (Some(resume_id), Some(previous)) = (resume_id.filter(|id| !id.is_empty()), previous.as_ref())
      && let Err(error) =
        claude_accounts::move_transcript(resume_id, Path::new(&previous.config_dir), Path::new(&chosen.config_dir))
    {
      if !claude_accounts::is_newer_transcript_refusal(&error) {
        return Err(LaunchRefused {
          message: format!("Claude account switch failed: {error}"),
          failure: MemberFailure::Other,
          resets_at: None,
        });
      }
      adopt_transcript_holder(ctx, Some(resume_id), &chosen, Some(&previous.label), GUARD_REFUSED_NEWER_TRANSCRIPT)
        .await
        .map_err(|error| refusal(error, MemberFailure::Other, None))?;
    }
    if let Some(previous_label) = previous_label.as_deref() {
      let reason = placement
        .skipped
        .iter()
        .find(|skip| skip.slot.account_label.as_deref() == Some(previous_label))
        .map_or("turn_start", |skip| skip.code);
      log_account_switch(ctx, previous_label, &chosen.label, &placement, SwitchMode::Handoff, reason);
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
    (ctx.record_account)(chosen.label.clone()).await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
  }
  report_empty_credentials(state, ctx).await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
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

async fn report_login_required(
  ctx: &LaunchContext,
  account: &charliebot_core::accounts::ClaudeAccount,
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
  account: &charliebot_core::accounts::ClaudeAccount,
) -> anyhow::Result<()> {
  claude_pool::record_auth_failure(pool, &ctx.cfg, option, &account.label, claude_accounts::now_or(None))?;
  report_login_required(ctx, account, claude_relay::LOGIN_REASON_AUTH_FAILED).await
}

async fn report_empty_credentials(state: &ClaudeAccountStateRef, ctx: &LaunchContext) -> anyhow::Result<()> {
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
  current: &charliebot_core::accounts::ClaudeAccount,
  session_id: Option<&str>,
  reason: &str,
  used: &HashSet<String>,
  relays: usize,
) -> Result<Placement, LaunchRefused> {
  let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
    return Err(LaunchRefused {
      message: "Claude account relay impossible: the run produced no session id to resume.".to_string(),
      failure: MemberFailure::Other,
      resets_at: None,
    });
  };
  let pool_choice = if ctx.kind == LaunchKind::Turn { Some(state.pool_choice.lock().await) } else { None };
  let now = claude_accounts::now_or(None);
  let run_key = claude_accounts::run_key(ctx);
  let mut excluded = used.iter().map(|label| claude_pool::login_slot(&ctx.option, label)).collect::<Vec<_>>();
  excluded.push(claude_pool::login_slot(&ctx.option, &current.label));
  // A warning relay moves only to a login a reading has measured, and prefers one below the line. A rejected relay
  // takes any unused login, measured or not.
  let warning = reason == claude_relay::RELAY_WARNING;
  let request = PlaceRequest {
    excluded,
    same_option: true,
    preferred_tier: warning.then_some(Tier::Healthy),
    require_measured: warning,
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
  let moved =
    claude_accounts::move_transcript(session_id, Path::new(&current.config_dir), Path::new(&next.account.config_dir));
  match moved {
    Ok(_) => {}
    Err(error) if claude_accounts::is_newer_transcript_refusal(&error) && ctx.kind == LaunchKind::Turn => {
      adopt_transcript_holder(
        ctx,
        Some(session_id),
        &next.account,
        Some(&current.label),
        GUARD_REFUSED_NEWER_TRANSCRIPT,
      )
      .await
      .map_err(|error| refusal(error, MemberFailure::Other, None))?;
      log_account_switch(ctx, &current.label, &next.account.label, &next, SwitchMode::Relay, reason);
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
  let (context_tokens, _) = (ctx.context_state)().await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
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

fn refusal(error: anyhow::Error, failure: MemberFailure, resets_at: Option<UtcDateTime>) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure, resets_at }
}

pub type ClaudeAccountStateRef = Arc<claude_accounts::ClaudeAccountState>;

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::{Duration, UNIX_EPOCH};

  use charliebot_agents::quota_ledger::DEFAULT_COOLDOWN;
  use charliebot_agents::slot_reservation::ReservationHandle;
  use charliebot_registry::backend::{ContextStateFn, EmitFn, RecordAccountFn, RunningTurnsFn};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::RunKind;
  use tokio::sync::Barrier;

  use crate::login_dirs;
  use crate::test_support::PoolFixture;

  use super::*;

  /// The owners of a Claude home whose logins are `accounts`, over the `fable` option.
  fn owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
    crate::test_support::pool_fixture(home, &crate::test_support::claude_config(accounts)).unwrap()
  }

  /// The login a turn of `meta` takes, with the turn's cold flag and its reservation, as the turn placement chooses
  /// them. `None` when no login is selectable.
  /// Observes a rate-limit event for `label` at `now` in the fixture's state, and holds the login out of the scope a
  /// rejection names in the pool's ledger.
  fn observe(fixture: &PoolFixture, label: &str, info: &serde_json::Value, now: UtcDateTime) {
    claude_accounts::observe_rate_limit(&fixture.state, label, info, Some(now));
    let option = fixture.cfg.backends.options[0].clone();
    if let Some(rejection) = claude_accounts::rejection_of(info, Some(&option.model)) {
      claude_pool::record_rejection(&fixture.pool, &fixture.cfg, &option, label, &rejection, "rejected", now).unwrap();
    }
  }

  /// Samples `label`'s usage panel at `now`, its five-hour window at `utilization` (a ratio) resetting at `resets_at`.
  fn observe_panel(fixture: &PoolFixture, label: &str, utilization: f64, resets_at: UtcDateTime, now: UtcDateTime) {
    let panel = serde_json::json!({
      "fetched_at": now.to_str(),
      "windows": [{"utilization": utilization * 100.0, "window_minutes": 300, "resets_at": resets_at.to_str()}],
    });
    claude_accounts::observe_usage_panel(&fixture.state, label, &panel);
  }

  /// Holds `label` out of every model for an authentication refused at `now`, for the default cooldown.
  fn refuse_auth(fixture: &PoolFixture, label: &str, now: UtcDateTime) {
    let option = fixture.cfg.backends.options[0].clone();
    claude_pool::record_auth_failure(&fixture.pool, &fixture.cfg, &option, label, now).unwrap();
  }

  fn choose_turn_account(
    fixture: &PoolFixture,
    meta: &SessionMetadata,
    last_request_at: Option<UtcDateTime>,
    now: Option<UtcDateTime>,
    running_turns: &[SessionMetadata],
    is_resuming: bool,
    run_id: &str,
  ) -> anyhow::Result<(Option<charliebot_core::accounts::ClaudeAccount>, bool, Option<Arc<ReservationHandle>>)> {
    let option = fixture.cfg.backends.options[0].clone();
    let chosen = claude_pool::choose_turn(
      &fixture.pool,
      &fixture.cfg,
      &fixture.state,
      &option,
      meta,
      last_request_at,
      is_resuming,
      running_turns,
      run_id,
      claude_accounts::now_or(now),
    )?;
    Ok(match chosen {
      Ok((placement, cold)) => (Some(placement.account), cold, Some(placement.handle)),
      Err(_) => (None, false, None),
    })
  }
  fn context(
    cfg: Arc<charliebot_core::config::CharlieBotConfig>,
    session_id: &str,
    account_label: Option<&str>,
    held_native_id: Option<&str>,
    running_turns: RunningTurnsFn,
    record_account: RecordAccountFn,
  ) -> LaunchContext {
    let option = cfg.backends.options[0].clone();
    let mut metadata = SessionMetadata::new(session_id, "Session", TaskProfile::Manager);
    claude_metadata::set_account(&mut metadata, account_label);
    let session_meta = Arc::new(std::sync::Mutex::new(metadata));
    let emit: EmitFn = Arc::new(|_| Box::pin(async { Ok(()) }));
    let context_state: ContextStateFn = Arc::new(|| Box::pin(async { Ok((None, None)) }));
    LaunchContext {
      cfg,
      option,
      session_meta,
      kind: LaunchKind::Turn,
      run_kind: RunKind::ManagerTurn,
      cwd: std::path::PathBuf::from("/synthetic/cwd"),
      base_env: Arc::new(charliebot_registry::backend::Env::new()),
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
    std::fs::write(path.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
      .unwrap();
  }

  async fn record_hook_entry(arrivals: Arc<AtomicUsize>, seen: Arc<std::sync::Mutex<Vec<usize>>>) {
    seen.lock().unwrap().push(arrivals.fetch_add(1, Ordering::SeqCst) + 1);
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

  #[test]
  fn in_place_account_label_is_busy_without_recording_it_first() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let mut running = SessionMetadata::new("running", "Running", TaskProfile::Manager);
    claude_metadata::set_account(&mut running, Some("a"));
    let running = Arc::new(std::sync::Mutex::new(running));
    let running_turns = {
      let running = Arc::clone(&running);
      Arc::new(move || vec![running.lock().unwrap().clone()]) as RunningTurnsFn
    };
    let current = SessionMetadata::new("current", "Current", TaskProfile::Manager);

    let (chosen, _, _) = choose_turn_account(&fixture, &current, None, None, &running_turns(), false, "run").unwrap();

    assert_eq!(chosen.unwrap().label, "b");
  }

  #[test]
  fn choose_turn_account_replays_the_2026_10_19_line_bounce() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let labels = ["main", "ext-1", "ext-2", "ext-3", "ext-4", "invite-1"];
    let directories = labels.map(|label| root.path().join(label));
    for directory in &directories {
      account_credentials(directory);
    }
    let accounts =
      labels.iter().zip(&directories).map(|(label, directory)| (*label, directory.as_path())).collect::<Vec<_>>();
    let fixture = owners(&home, &accounts);
    let now = UtcDateTime::parse("2026-10-19T23:23:37Z").unwrap();
    let readings =
      [("ext-3", 0.07), ("invite-1", 0.23), ("ext-4", 0.47), ("ext-1", 0.73), ("main", 0.96), ("ext-2", 0.90)];
    let resets_at = UtcDateTime::parse("2026-10-20T02:23:37Z").unwrap();
    for (label, utilization) in readings {
      let info = serde_json::json!({"unifiedWindows":{"five_hour":{"utilization":utilization}}});
      observe(&fixture, label, &info, now);
      observe_panel(&fixture, label, utilization, resets_at, now);
    }
    let running = ["ext-3", "invite-1", "ext-4", "ext-1", "main"]
      .into_iter()
      .enumerate()
      .map(|(index, label)| {
        let mut holder = SessionMetadata::new(format!("other-{index}"), "Other", TaskProfile::Manager);
        claude_metadata::set_account(&mut holder, Some(label));
        holder
      })
      .collect::<Vec<_>>();
    let mut current = SessionMetadata::new("current", "Current", TaskProfile::Manager);
    claude_metadata::set_account(&mut current, Some("ext-4"));
    let last_request = UtcDateTime::parse("2026-10-19T23:13:37Z").unwrap();

    let (chosen, cold, _) =
      choose_turn_account(&fixture, &current, Some(last_request), Some(now), &running, true, "run").unwrap();

    assert_eq!(chosen.map(|account| account.label), Some("ext-3".to_string()));
    assert!(!cold);
  }

  /// A turn that opens a fresh conversation picks even though its recorded login is warm and under the line. A turn
  /// that resumes the conversation keeps the login, and its placement holds a handle.
  #[test]
  fn a_fresh_conversation_picks_even_when_the_kept_login_is_warm_and_under_the_line() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    // "a" is warm (a request ten minutes ago) and under the line, but six runs hold all of its five-hour headroom.
    let info =
      serde_json::json!({"unifiedWindows":{"five_hour":{"utilization":0.70},"seven_day":{"utilization":0.10}}});
    observe(&fixture, "a", &info, now);
    let slot = claude_pool::login_slot(&fixture.cfg.backends.options[0], "a");
    let _holds = (0..6)
      .map(|index| claude_pool::reserve(&fixture.pool, &fixture.cfg, &slot, &format!("run-{index}"), now).unwrap())
      .collect::<Vec<_>>();
    let mut current = SessionMetadata::new("current", "Current", TaskProfile::Manager);
    claude_metadata::set_account(&mut current, Some("a"));
    let last_request = UtcDateTime::parse("2025-01-01T11:50:00Z").unwrap();

    let (chosen, cold, _) =
      choose_turn_account(&fixture, &current, Some(last_request), Some(now), &[], false, "turn-run").unwrap();
    assert_eq!(chosen.unwrap().label, "b", "a fresh conversation picks even though the kept login qualifies");
    assert!(!cold);

    let (kept, cold, handle) =
      choose_turn_account(&fixture, &current, Some(last_request), Some(now), &[], true, "turn-run").unwrap();
    assert_eq!(kept.unwrap().label, "a", "a resuming turn keeps its login");
    assert!(!cold);
    assert!(handle.is_some(), "the kept placement holds a handle");
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn concurrent_placements_choose_distinct_accounts() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let state = Arc::clone(&fixture.state);
    let metadata_a = Arc::new(std::sync::Mutex::new(SessionMetadata::new("turn-a", "A", TaskProfile::Manager)));
    let metadata_b = Arc::new(std::sync::Mutex::new(SessionMetadata::new("turn-b", "B", TaskProfile::Manager)));
    let running_a: RunningTurnsFn = {
      let metadata_b = Arc::clone(&metadata_b);
      Arc::new(move || vec![metadata_b.lock().unwrap().clone()])
    };
    let running_b: RunningTurnsFn = {
      let metadata_a = Arc::clone(&metadata_a);
      Arc::new(move || vec![metadata_a.lock().unwrap().clone()])
    };
    let mut ctx_a = context(cfg.clone(), "turn-a", None, None, running_a, record_account());
    let mut ctx_b = context(cfg, "turn-b", None, None, running_b, record_account());
    ctx_a.session_meta = Arc::clone(&metadata_a);
    ctx_b.session_meta = Arc::clone(&metadata_b);
    let arrivals = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pool = Arc::clone(&fixture.pool);
    let placement_a = {
      let state = Arc::clone(&state);
      let pool = Arc::clone(&pool);
      let arrivals = Arc::clone(&arrivals);
      let barrier = Arc::clone(&barrier);
      let seen = Arc::clone(&seen);
      tokio::spawn(async move {
        barrier.wait().await;
        place_turn_with_hook(&state, &pool, &ctx_a, None, None, None, None, record_hook_entry(arrivals, seen))
          .await
          .unwrap()
      })
    };
    let placement_b = {
      let state = Arc::clone(&state);
      let pool = Arc::clone(&pool);
      let arrivals = Arc::clone(&arrivals);
      let barrier = Arc::clone(&barrier);
      let seen = Arc::clone(&seen);
      tokio::spawn(async move {
        barrier.wait().await;
        place_turn_with_hook(&state, &pool, &ctx_b, None, None, None, None, record_hook_entry(arrivals, seen))
          .await
          .unwrap()
      })
    };
    let account_a = placement_a.await.unwrap();
    let account_b = placement_b.await.unwrap();
    assert_ne!(account_a.account.label, account_b.account.label);
    let mut seen = seen.lock().unwrap().clone();
    seen.sort_unstable();
    assert_eq!(seen, [1, 2]);
  }

  #[tokio::test]
  async fn newer_transcript_refusal_adopts_holder_under_pool_lock() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let state = Arc::clone(&fixture.state);
    refuse_auth(&fixture, "a", UtcDateTime::now());
    let source = account_a.join("projects/p/session-id.jsonl");
    let destination = account_b.join("projects/p/session-id.jsonl");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::write(&source, "same transcript\n").unwrap();
    std::fs::write(&destination, "same transcript\n").unwrap();
    std::fs::File::open(&source)
      .unwrap()
      .set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000)))
      .unwrap();
    std::fs::File::open(&destination)
      .unwrap()
      .set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)))
      .unwrap();
    let account_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record_account: RecordAccountFn = {
      let state = Arc::clone(&state);
      let account_calls = Arc::clone(&account_calls);
      Arc::new(move |_| {
        let state = Arc::clone(&state);
        let account_calls = Arc::clone(&account_calls);
        Box::pin(async move {
          account_calls.lock().unwrap().push(state.pool_choice.try_lock().is_err());
          Ok(())
        })
      })
    };
    let running_turns: RunningTurnsFn = Arc::new(Vec::new);
    let ctx = context(cfg, "turn", Some("a"), Some("session-id"), running_turns, record_account);
    tokio::time::timeout(
      Duration::from_secs(5),
      place_turn(&state, &fixture.pool, &ctx, Some("session-id"), None, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(claude_metadata::account_of(&session_metadata(&ctx)).as_deref(), Some("b"));
    assert_eq!(*account_calls.lock().unwrap(), [true, false]);
  }

  /// Every login of the pool under its authentication-failure disable refuses the turn as an access refusal, and the
  /// refusal names the earliest disable end rather than a quota reset.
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
    refuse_auth(&fixture, "b", UtcDateTime::parse("2025-01-01T12:05:00Z").unwrap());
    let ctx = context(cfg, "turn", None, None, Arc::new(Vec::new), record_account());

    let refused = place_turn(&state, &fixture.pool, &ctx, None, None, None, Some(first))
      .await
      .expect_err("no login can take the turn");

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(refused.resets_at, Some(UtcDateTime::parse("2025-01-01T12:30:00Z").unwrap()));
  }

  /// A relay whose next login is under its failure disable refuses with the same classification and recovery time.
  #[tokio::test]
  async fn a_relay_with_no_usable_login_carries_the_refusal_and_the_earliest_recovery() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    let b = root.path().join("b");
    account_credentials(&a);
    account_credentials(&b);
    let fixture = owners(&home, &[("a", &a), ("b", &b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let state = Arc::clone(&fixture.state);
    let failed = UtcDateTime::now();
    refuse_auth(&fixture, "a", failed);
    refuse_auth(&fixture, "b", failed);
    let current = claude_accounts::account_by_label(&cfg, Some("a")).unwrap().unwrap();
    let ctx = context(cfg, "turn", Some("a"), None, Arc::new(Vec::new), record_account());

    let refused =
      prepare_relay(&fixture.pool, &state, &ctx, &current, Some("session-id"), "quota_error", &HashSet::new(), 0)
        .await
        .expect_err("no login can take the relay");

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(refused.resets_at, Some(UtcDateTime::from(failed.into_inner() + DEFAULT_COOLDOWN)));
  }
}
