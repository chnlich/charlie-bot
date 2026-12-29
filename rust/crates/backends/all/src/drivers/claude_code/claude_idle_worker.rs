//! Idle compaction for a Claude worker session whose turn ended with a pending trigger. The worker has no master
//! metadata, so its transcript is found from the latest run record that the task layer passes in.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::config::source::host_config_file_name;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_services::backend::WorkerIdleArmContext;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::Value;

use super::claude_idle_compaction::{
  IdleCandidate, IdleCompaction, IdleFacts, IdleTimerInput, account_for_session,
};
use super::claude_idle_run::{
  IdleRunSpec, ReservationSlot, busy_check, candidate_reservation, compaction_run,
};
use super::claude_idle_startup::{StartupIdle, classify};
use super::{claude_accounts, claude_compaction, claude_launch, login_dirs};

/// What the worker's transcript says about its last main-thread request.
#[derive(Debug, PartialEq)]
struct TranscriptState {
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  compacted_after_request: bool,
}

fn row_timestamp(row: &Value) -> anyhow::Result<UtcDateTime> {
  let text =
    row.get("timestamp").and_then(Value::as_str).context("transcript row has no timestamp")?;
  Ok(UtcDateTime::parse(text)?)
}

fn is_sidechain(row: &Value) -> bool {
  row.get(event_types::PARENT_TOOL_USE_ID).and_then(Value::as_str).is_some_and(|id| !id.is_empty())
}

/// Reads the last main-thread request that carries usage, and whether a compaction followed it.
fn transcript_state(path: &Path) -> anyhow::Result<TranscriptState> {
  let mut state =
    TranscriptState { context_tokens: None, last_request_at: None, compacted_after_request: false };
  for row in claude_compaction::read_transcript_rows(path, &["\"usage\""])? {
    if row.get("type").and_then(Value::as_str) != Some("assistant") || is_sidechain(&row) {
      continue;
    }
    let Some(usage) = row.pointer(event_types::MESSAGE_USAGE_POINTER) else {
      continue;
    };
    let tokens: i64 = [
      event_types::USAGE_INPUT_TOKENS,
      event_types::USAGE_CACHE_CREATION_INPUT_TOKENS,
      event_types::USAGE_CACHE_READ_INPUT_TOKENS,
    ]
    .iter()
    .map(|field| usage.get(*field).and_then(Value::as_i64).unwrap_or(0))
    .sum();
    if tokens > 0 {
      state.context_tokens = Some(tokens);
      state.last_request_at = Some(row_timestamp(&row)?);
    }
  }
  if let Some(request_at) = state.last_request_at {
    let marker = format!("\"{}\"", event_types::COMPACT_BOUNDARY);
    for row in claude_compaction::read_transcript_rows(path, &[&marker])? {
      let is_boundary =
        row.get("subtype").and_then(Value::as_str) == Some(event_types::COMPACT_BOUNDARY);
      if is_boundary && row_timestamp(&row)? > request_at {
        state.compacted_after_request = true;
      }
    }
  }
  Ok(state)
}

/// The account and transcript of the worker's Claude session: a pool copy for a pooled option, else the login's copy.
fn locate(
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  resume_id: &str,
  default_dir: &Path,
) -> anyhow::Result<Option<(ClaudeAccount, PathBuf)>> {
  if claude_accounts::is_pooled(option, cfg) {
    return claude_accounts::newest_transcript_copy(cfg, resume_id);
  }
  let Some(account) = account_for_session(cfg, option, None, default_dir)? else {
    return Ok(None);
  };
  let path = claude_accounts::transcript_path(Path::new(&account.config_dir), resume_id)?;
  Ok(path.map(|path| (account, path)))
}

/// Arms the worker's 54-minute idle compaction from its transcript's last request, unless its runs write a five-minute
/// cache. The fire-time gate (the `IdleStartGate`) checks the task and its trigger; `should_compact` checks the
/// transcript again when the timer fires.
pub fn arm(ctx: WorkerIdleArmContext<'_>) -> BoxFuture<'_, anyhow::Result<()>> {
  Box::pin(async move {
    let WorkerIdleArmContext {
      features,
      option,
      session_id,
      resume_id,
      run_kind,
      cwd,
      base_env,
      emit,
      compaction,
      gate,
    } = ctx;
    let idle = IdleCompaction::shared();
    idle.disarm(session_id);
    // A five-minute cache has expired long before the idle deadline, so the compaction would pay for the whole context.
    if claude_launch::use_short_cache(run_kind, Some(&option.model), option.billing, &base_env) {
      return Ok(());
    }
    let cfg = features
      .config
      .get()
      .with_context(|| format!("loading {} for worker idle compaction", host_config_file_name()))?;
    let default_dir = login_dirs::claude_config_dir()?;
    let read_cfg = Arc::clone(&cfg);
    let read_option = option.clone();
    let read_resume_id = resume_id.to_string();
    let armed_at = claude_accounts::on_blocking_pool(move || {
      let Some((_, transcript)) = locate(&read_cfg, &read_option, &read_resume_id, &default_dir)?
      else {
        return Ok(None);
      };
      Ok(transcript_state(&transcript)?.last_request_at)
    })
    .await?;
    let Some(armed_at) = armed_at else {
      return Ok(());
    };
    if classify(UtcDateTime::now().into_inner() - armed_at.into_inner()) == StartupIdle::Expired {
      return Ok(());
    }
    let compaction = compaction.unwrap_or_else(super::claude_idle_run::compaction_runner);
    let features_for_inspect = Arc::clone(features);
    let option_for_inspect = option.clone();
    let session_id_for_inspect = session_id.to_string();
    let resume_id_for_inspect = resume_id.to_string();
    let cwd_for_inspect = cwd.clone();
    let base_env_for_inspect = base_env.clone();
    let emit_for_inspect = Arc::clone(&emit);
    let compaction_for_inspect = Arc::clone(&compaction);
    let gate_for_inspect = Arc::clone(&gate);
    let reservation_slot: ReservationSlot = Arc::new(Mutex::new(None));
    let slot_for_inspect = Arc::clone(&reservation_slot);
    let inspect = Arc::new(move |_now| {
      let cfg = features_for_inspect.config.get().with_context(|| {
        format!("loading {} for worker idle compaction", host_config_file_name())
      })?;
      let default_dir = login_dirs::claude_config_dir()?;
      let Some((account, transcript)) =
        locate(&cfg, &option_for_inspect, &resume_id_for_inspect, &default_dir)?
      else {
        return Ok(None);
      };
      let state = transcript_state(&transcript)?;
      let facts = IdleFacts {
        archived: false,
        // The run record fixes the backend option that the worker's latest run names.
        backend_unchanged: true,
        turn_busy: false,
        armed_at: Some(armed_at),
        last_request_at: state.last_request_at,
        compacted_after_request: state.compacted_after_request,
        context_tokens: state.context_tokens,
        resume_id: Some(resume_id_for_inspect.clone()),
        transcript_present: true,
      };
      let run = compaction_run(IdleRunSpec {
        registry: Arc::clone(&features_for_inspect.hooks),
        cfg: Arc::clone(&cfg),
        option: option_for_inspect.clone(),
        account: Some(account),
        session_id: session_id_for_inspect.clone(),
        cc_session_id: Some(resume_id_for_inspect.clone()),
        run_kind,
        cwd: cwd_for_inspect.clone(),
        base_env: base_env_for_inspect.clone(),
        emit: Arc::clone(&emit_for_inspect),
        pre_tokens: state.context_tokens,
        compaction: Arc::clone(&compaction_for_inspect),
        gate: Arc::clone(&gate_for_inspect),
        reserved: candidate_reservation(&slot_for_inspect),
      });
      Ok(Some(IdleCandidate {
        facts,
        idle_tokens: cfg.accounts.claude_compaction.idle_tokens,
        run,
      }))
    });
    let is_busy = busy_check(Arc::clone(&gate), reservation_slot);
    idle.arm(IdleTimerInput { session_id: session_id.to_string(), armed_at, inspect, is_busy });
    Ok(())
  })
}

#[cfg(test)]
mod tests {
  use tempfile::TempDir;

  use super::*;

  fn write_transcript(rows: &[&str]) -> TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("session.jsonl"), rows.join("\n"))
      .expect("transcript is written");
    dir
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).expect("timestamp parses")
  }

  #[test]
  fn the_state_is_the_last_main_thread_request_with_its_compaction_flag() {
    let before_request =
      r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-09T23:59:00Z"}"#;
    let first = r#"{"type":"assistant","timestamp":"2026-12-10T00:00:00Z","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":120000}}}"#;
    let sidechain = r#"{"type":"assistant","timestamp":"2026-12-10T00:10:00Z","parent_tool_use_id":"toolu_1","message":{"usage":{"input_tokens":1,"cache_read_input_tokens":5}}}"#;
    let last = r#"{"type":"assistant","timestamp":"2026-12-10T00:20:00Z","message":{"usage":{"input_tokens":3,"cache_creation_input_tokens":2000,"cache_read_input_tokens":130000}}}"#;
    let boundary_after =
      r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-10T00:30:00Z"}"#;
    let open = write_transcript(&[before_request, first, sidechain, last]);
    let state = transcript_state(&open.path().join("session.jsonl")).expect("transcript reads");
    assert_eq!(
      state,
      TranscriptState {
        context_tokens: Some(132_003),
        last_request_at: Some(at("2026-12-10T00:20:00Z")),
        compacted_after_request: false,
      }
    );
    let compacted = write_transcript(&[first, last, boundary_after]);
    let state =
      transcript_state(&compacted.path().join("session.jsonl")).expect("transcript reads");
    assert!(state.compacted_after_request);
  }
}
