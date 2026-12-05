//! Account placement and transcript adoption for Claude manager turns.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use super::{claude_accounts, claude_compaction, claude_metadata, claude_relay};
use charliebot_core::config::CharlieBotConfig;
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

/// The login a placement put a run on and the reservation handle that holds the placement.
#[derive(Debug)]
pub struct AccountPlacement {
  pub account: charliebot_core::accounts::ClaudeAccount,
  pub handle: Option<Arc<claude_accounts::ReservationHandle>>,
}

#[allow(clippy::too_many_arguments)]
pub fn choose_turn_account(
  state: &claude_accounts::ClaudeAccountState,
  cfg: &CharlieBotConfig,
  session_meta: &SessionMetadata,
  model: Option<&str>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
  account_pool: Option<&str>,
  running_turns: &[SessionMetadata],
  is_resuming: bool,
  run_id: &str,
) -> anyhow::Result<(
  Option<charliebot_core::accounts::ClaudeAccount>,
  bool,
  Option<Arc<claude_accounts::ReservationHandle>>,
)> {
  let moment = claude_accounts::now_or(now);
  let current_label = claude_metadata::account_of(session_meta);
  let current = claude_accounts::account_by_label(cfg, current_label.as_deref())?;
  let cold = claude_compaction::cache_expired(last_request_at, Some(moment));
  let busy = running_turns
    .iter()
    .filter(|metadata| metadata.id != session_meta.id)
    .filter_map(claude_metadata::account_of)
    .collect::<BTreeSet<_>>();
  if let Some(current) = current.as_ref()
    && is_resuming
    && claude_accounts::in_pool(cfg, &current.label, account_pool)?
    && !busy.contains(&current.label)
    && !cold
    && claude_accounts::healthy(state, current, Some(moment))
  {
    let reading = claude_accounts::latest_reading(state, &current.label, model, Some(moment));
    let rejected = claude_accounts::rejected_until(state, &current.label, model, Some(moment)).is_some();
    if reading.as_ref().is_none_or(|reading| reading.utilization < claude_accounts::WARNING_UTILIZATION && !rejected) {
      let handle = claude_accounts::reserve_on(state, run_id, &current.label, "redirect", Some(moment));
      return Ok((Some(current.clone()), cold, Some(handle)));
    }
  }
  let busy = busy.into_iter().collect::<BTreeSet<_>>();
  let reservation = claude_accounts::reserve_pick(
    state,
    cfg,
    model,
    &Default::default(),
    Some(&busy),
    Some(moment),
    account_pool,
    run_id,
  )?;
  Ok((reservation.as_ref().map(|pick| pick.account.clone()), cold, reservation.map(|pick| pick.handle)))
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
  ctx: &LaunchContext,
  resume_id: Option<&str>,
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
) -> Result<AccountPlacement, LaunchRefused> {
  place_turn_with_hook(state, ctx, resume_id, context_tokens, last_request_at, now, std::future::ready(())).await
}

async fn place_turn_with_hook<F>(
  state: &ClaudeAccountStateRef,
  ctx: &LaunchContext,
  resume_id: Option<&str>,
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
  after_running_turns: F,
) -> Result<AccountPlacement, LaunchRefused>
where
  F: Future<Output = ()> + Send,
{
  let pool_choice = state.pool_choice.lock().await;
  probe_reconcile_label(ctx, resume_id).await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let running_turns =
    read_running_turns(ctx.running_turns.as_ref()).map_err(|error| refusal(error, MemberFailure::Other, None))?;
  after_running_turns.await;
  let meta = session_metadata(ctx);
  let account_pool = claude_accounts::option_pool(&ctx.option);
  let (chosen, cold, handle) = choose_turn_account(
    state,
    &ctx.cfg,
    &meta,
    Some(&ctx.option.model),
    last_request_at,
    now,
    account_pool.as_deref(),
    &running_turns,
    resume_id.is_some_and(|id| !id.is_empty()),
    &claude_accounts::run_key(ctx),
  )
  .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let Some(chosen) = chosen else {
    let message =
      claude_relay::pool_exhausted_message(state, &ctx.cfg, Some(&ctx.option.model), now, account_pool.as_deref())
        .map_err(|error| refusal(error, MemberFailure::Other, None))?;
    let no_login =
      claude_accounts::no_usable_login(state, &ctx.cfg, Some(&ctx.option.model), now, account_pool.as_deref())
        .map_err(|error| refusal(error, MemberFailure::Other, None))?;
    return Err(LaunchRefused { message, failure: no_login.failure, resets_at: no_login.recovers_at });
  };
  let previous = claude_accounts::account_by_label(&ctx.cfg, claude_metadata::account_of(&meta).as_deref())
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
  Ok(AccountPlacement { account: chosen, handle })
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

pub async fn report_login_failure(
  state: &ClaudeAccountStateRef,
  ctx: &LaunchContext,
  account: &charliebot_core::accounts::ClaudeAccount,
) -> anyhow::Result<()> {
  claude_accounts::record_auth_failure(state, &account.label, None);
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

/// Moves a run off `current` to a login it has not used. `used` holds the logins the run has launched on.
pub async fn prepare_relay(
  state: &ClaudeAccountStateRef,
  ctx: &LaunchContext,
  current: &charliebot_core::accounts::ClaudeAccount,
  session_id: Option<&str>,
  reason: Option<&str>,
  used: &HashSet<String>,
  relays: usize,
) -> Result<AccountPlacement, LaunchRefused> {
  let account_pool = claude_accounts::option_pool(&ctx.option);
  let pool_choice = if ctx.kind == LaunchKind::Turn { Some(state.pool_choice.lock().await) } else { None };
  let movement = claude_relay::relay_move_excluding(
    state,
    &ctx.cfg,
    Some(&ctx.option.model),
    current,
    used,
    session_id,
    None,
    account_pool.as_deref(),
    &claude_accounts::run_key(ctx),
  )
  .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  let Some(next) = movement.account else {
    let message = movement.error.expect("failed account move has an error");
    if let Some(holder) = movement.refused_holder.filter(|_| ctx.kind == LaunchKind::Turn) {
      adopt_transcript_holder(ctx, session_id, &holder, Some(&current.label), GUARD_REFUSED_NEWER_TRANSCRIPT)
        .await
        .map_err(|error| refusal(error, MemberFailure::Other, None))?;
      return Ok(AccountPlacement { account: holder, handle: movement.handle });
    }
    let (failure, resets_at) = if movement.pool_exhausted {
      let no_login =
        claude_accounts::no_usable_login(state, &ctx.cfg, Some(&ctx.option.model), None, account_pool.as_deref())
          .map_err(|error| refusal(error, MemberFailure::Other, None))?;
      (no_login.failure, no_login.recovers_at)
    } else {
      (MemberFailure::Other, None)
    };
    return Err(LaunchRefused { message, failure, resets_at });
  };
  if ctx.kind == LaunchKind::Turn {
    claude_metadata::set_account(
      &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
      Some(&next.label),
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
      to_account = next.label,
      "master_cc_account_relay"
    ),
    LaunchKind::Task => tracing::warn!(
      target: AGENTS_LOG_TARGET,
      session = %meta.id,
      reason,
      from_account = current.label,
      to_account = next.label,
      relays,
      "worker_account_relay"
    ),
  }
  let (context_tokens, _) = (ctx.context_state)().await.map_err(|error| refusal(error, MemberFailure::Other, None))?;
  if ctx.kind == LaunchKind::Turn
    && claude_compaction::relay_compaction_wanted(&ctx.cfg, Some(&ctx.option.model), context_tokens)
      .map_err(|error| refusal(error, MemberFailure::Other, None))?
  {
    let session_id = session_id.expect("a successful relay has a session id");
    compact_session_transcript(ctx, session_id, &next, "relay", context_tokens)
      .await
      .map_err(|error| refusal(error, MemberFailure::Other, None))?;
  }
  Ok(AccountPlacement { account: next, handle: movement.handle })
}

fn refusal(error: anyhow::Error, failure: MemberFailure, resets_at: Option<UtcDateTime>) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure, resets_at }
}

pub type ClaudeAccountStateRef = Arc<claude_accounts::ClaudeAccountState>;

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::{Duration, UNIX_EPOCH};

  use charliebot_registry::Registry;
  use charliebot_registry::backend::{ContextStateFn, EmitFn, RecordAccountFn, RunningTurnsFn};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::RunKind;
  use tokio::sync::Barrier;

  use crate::login_dirs;

  use super::*;

  fn config(home: &Path, accounts: &[(&str, &Path)]) -> charliebot_core::config::CharlieBotConfig {
    std::fs::create_dir_all(home).unwrap();
    let mut configured = String::new();
    let mut labels = Vec::new();
    for (label, path) in accounts {
      configured.push_str(&format!("    - label: {label}\n      config_dir: '{}'\n", path.display()));
      labels.push((*label).to_string());
    }
    std::fs::write(
      home.join("config.yaml"),
      format!(
        "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n      account_pool: alpha\naccounts:\n  claude:\n{configured}  claude_pools:\n    alpha: [{}]\n",
        labels.join(", ")
      ),
    )
    .unwrap();
    let mut registry = Registry::new();
    registry.register_package("backends.claude_code", crate::register).unwrap();
    registry.load_config(home).unwrap()
  }

  fn context(
    cfg: charliebot_core::config::CharlieBotConfig,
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
      cfg: Arc::new(cfg),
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
    let cfg = config(&home, &[("a", &account_a), ("b", &account_b)]);
    let state = claude_accounts::ClaudeAccountState::new();
    let mut running = SessionMetadata::new("running", "Running", TaskProfile::Manager);
    claude_metadata::set_account(&mut running, Some("a"));
    let running = Arc::new(std::sync::Mutex::new(running));
    let running_turns = {
      let running = Arc::clone(&running);
      Arc::new(move || vec![running.lock().unwrap().clone()]) as RunningTurnsFn
    };
    let current = SessionMetadata::new("current", "Current", TaskProfile::Manager);

    let (chosen, _, _) = choose_turn_account(
      &state,
      &cfg,
      &current,
      Some("claude-fable-5-1"),
      None,
      None,
      Some("alpha"),
      &running_turns(),
      false,
      "run",
    )
    .unwrap();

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
    let cfg = config(&home, &accounts);
    let state = claude_accounts::ClaudeAccountState::new();
    let now = UtcDateTime::parse("2026-10-19T23:23:37Z").unwrap();
    let readings =
      [("ext-3", 0.07), ("invite-1", 0.23), ("ext-4", 0.47), ("ext-1", 0.73), ("main", 0.96), ("ext-2", 0.90)];
    for (label, utilization) in readings {
      let info = serde_json::json!({"unifiedWindows":{"five_hour":{"utilization":utilization}}});
      claude_accounts::observe_rate_limit(&state, label, &info, Some(now), None);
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

    let (chosen, cold, _) = choose_turn_account(
      &state,
      &cfg,
      &current,
      Some("claude-fable-5-1"),
      Some(last_request),
      Some(now),
      Some("alpha"),
      &running,
      true,
      "run",
    )
    .unwrap();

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
    let cfg = config(&home, &[("a", &account_a), ("b", &account_b)]);
    let state = claude_accounts::ClaudeAccountState::new();
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    // "a" is warm (a request ten minutes ago) and under the line, but six runs hold all of its five-hour headroom.
    let info =
      serde_json::json!({"unifiedWindows":{"five_hour":{"utilization":0.70},"seven_day":{"utilization":0.10}}});
    claude_accounts::observe_rate_limit(&state, "a", &info, Some(now), None);
    for index in 0..6 {
      claude_accounts::reserve_on(&state, &format!("run-{index}"), "a", "redirect", Some(now));
    }
    let mut current = SessionMetadata::new("current", "Current", TaskProfile::Manager);
    claude_metadata::set_account(&mut current, Some("a"));
    let last_request = UtcDateTime::parse("2025-01-01T11:50:00Z").unwrap();

    let (chosen, cold, _) = choose_turn_account(
      &state,
      &cfg,
      &current,
      Some("claude-fable-5-1"),
      Some(last_request),
      Some(now),
      Some("alpha"),
      &[],
      false,
      "turn-run",
    )
    .unwrap();
    assert_eq!(chosen.unwrap().label, "b", "a fresh conversation picks even though the kept login qualifies");
    assert!(!cold);

    let (kept, cold, handle) = choose_turn_account(
      &state,
      &cfg,
      &current,
      Some("claude-fable-5-1"),
      Some(last_request),
      Some(now),
      Some("alpha"),
      &[],
      true,
      "turn-run",
    )
    .unwrap();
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
    let cfg = config(&home, &[("a", &account_a), ("b", &account_b)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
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
    let placement_a = {
      let state = Arc::clone(&state);
      let arrivals = Arc::clone(&arrivals);
      let barrier = Arc::clone(&barrier);
      let seen = Arc::clone(&seen);
      tokio::spawn(async move {
        barrier.wait().await;
        place_turn_with_hook(&state, &ctx_a, None, None, None, None, record_hook_entry(arrivals, seen)).await.unwrap()
      })
    };
    let placement_b = {
      let state = Arc::clone(&state);
      let arrivals = Arc::clone(&arrivals);
      let barrier = Arc::clone(&barrier);
      let seen = Arc::clone(&seen);
      tokio::spawn(async move {
        barrier.wait().await;
        place_turn_with_hook(&state, &ctx_b, None, None, None, None, record_hook_entry(arrivals, seen)).await.unwrap()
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
    let cfg = config(&home, &[("a", &account_a), ("b", &account_b)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    claude_accounts::record_auth_failure(&state, "a", None);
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
    tokio::time::timeout(Duration::from_secs(5), place_turn(&state, &ctx, Some("session-id"), None, None, None))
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
    let cfg = config(&home, &[("a", &a), ("b", &b)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let first = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    claude_accounts::record_auth_failure(&state, "a", Some(first));
    claude_accounts::record_auth_failure(&state, "b", Some(UtcDateTime::parse("2025-01-01T12:05:00Z").unwrap()));
    let ctx = context(cfg, "turn", None, None, Arc::new(Vec::new), record_account());

    let refused =
      place_turn(&state, &ctx, None, None, None, Some(first)).await.expect_err("no login can take the turn");

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(refused.resets_at, Some(UtcDateTime::parse("2025-01-01T12:15:00Z").unwrap()));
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
    let cfg = config(&home, &[("a", &a), ("b", &b)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let failed = UtcDateTime::now();
    claude_accounts::record_auth_failure(&state, "a", Some(failed));
    claude_accounts::record_auth_failure(&state, "b", Some(failed));
    let current = claude_accounts::account_by_label(&cfg, Some("a")).unwrap().unwrap();
    let ctx = context(cfg, "turn", Some("a"), None, Arc::new(Vec::new), record_account());

    let refused = prepare_relay(&state, &ctx, &current, Some("session-id"), None, &HashSet::new(), 0)
      .await
      .expect_err("no login can take the relay");

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(
      refused.resets_at,
      Some(UtcDateTime::from(failed.into_inner() + claude_accounts::AUTH_FAILURE_COOLDOWN))
    );
  }
}
