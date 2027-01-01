//! The limits a manager turn and a worker run apply before they rerun their input on the same backend. A stated reset
//! is waited out through `AgentBackend::retry_after`; a temporary provider or gateway failure is retried after a short
//! backoff. A manager turn waits out a stated reset in any pool, since its retry resumes the same native session. A
//! worker run waits it out only when no other pool member can take the input, and otherwise fails over at once, so
//! that a waiting run adds no requests to the limit that refused it. A worker run's temporary failure fails over at
//! once when another pool member can take the input. A manager turn switches members only on a failure that records its
//! member out, so it reruns any other temporary failure on the same backend, in a pool too. Neither caller reruns an
//! attempt that failed temporarily after it produced output.
//!
//! A worker, review or verify run whose pool has no other member — `waits_alone` — also waits a rate limit out in its
//! own session under the longer bounds: a stated reset of up to `provider_refusal::MAX_WAIT_ALONE` and up to
//! `provider_refusal::MAX_WAITS_ALONE` waits in a row. Every other run keeps the shorter bounds, since a session's next
//! message or a pool member's takeover waits behind the turn.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use charliebot_agents::backend_pool::{MemberFailure, classify_member_failure};
use charliebot_agents::provider_refusal::MAX_WAIT;
use charliebot_agents::runner::{AgentRunner, RunOutcome};
use charliebot_agents::temporary_unavailable::is_temporary_unavailable_error;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types as ET;
use charliebot_core::model_id::SYNTHETIC_MODEL;
use charliebot_services::backend::{CLAUDE_SESSION_ID_FIELD, LaunchWatch};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::{SessionMetadata, ThreadMetadata};
use charliebot_store::run_records::RunKind;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::spawner_backends;

pub(crate) use charliebot_agents::provider_refusal::MAX_AUTOMATIC_RETRIES;

/// How many same-backend retries a temporary failure gets when no other pool member can take the input, so an input
/// runs at most four times. Three retries at `TEMPORARY_RETRY_BACKOFF` wait three minutes in total, inside `MAX_WAIT`:
/// a session's next message waits no longer behind a temporary retry than behind a stated reset.
pub(crate) const MAX_TEMPORARY_RETRIES: usize = 3;
/// The pause before each same-backend retry of a temporary failure. A gateway outage that clears in a minute is
/// retried in its clearing window, and the pause stays short enough that the session's next message is not held for
/// long.
pub(crate) const TEMPORARY_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// Whether an input that has had `retries` automatic retries waits out `reset` and runs again.
pub(crate) fn waits(retries: usize, reset: Duration) -> bool {
  retries < MAX_AUTOMATIC_RETRIES && reset <= MAX_WAIT
}

/// Whether a temporary failure of one attempt reruns the same input on the same backend. The bound must have room,
/// the attempt must have produced no output (a reply or a tool call already reached the user or an external system, and
/// a rerun would repeat it), and the failure must not move the input to another member of the run's pool.
pub(crate) fn retries_temporary_failure(
  retries: usize,
  produced_output: bool,
  fails_over: bool,
) -> bool {
  retries < MAX_TEMPORARY_RETRIES && !produced_output && !fails_over
}

/// Whether a stream event ends its attempt on a temporary provider or gateway failure. A present HTTP status decides
/// alone (`>= 500`); an absent or null status falls back to the message text. A spent quota and a request error (HTTP
/// 400, BadRequest) stay out: both fail fast, and neither clears on a rerun.
pub(crate) fn is_temporary_failure(event: &Value, message: &str) -> bool {
  let temporary = match event.get(ET::API_ERROR_STATUS) {
    None | Some(Value::Null) => is_temporary_unavailable_error(message),
    Some(status) => status.as_i64().is_some_and(|code| code >= 500),
  };
  temporary && !is_quota_end(message, None)
}

/// Whether a stream event is a synthetic API error message emitted by Claude Code before its `result` error event.
pub(crate) fn is_synthetic_api_error(event: &Value) -> bool {
  event.get("type").and_then(Value::as_str) == Some(ET::ASSISTANT)
    && event.get(ET::IS_API_ERROR_MESSAGE).and_then(Value::as_bool) == Some(true)
}

/// Whether a stream event is output that a rerun would repeat: an assistant text block with words, or a tool call.
/// Synthetic API errors, thinking, system and status events are not output.
pub(crate) fn is_output_event(event: &Value) -> bool {
  if is_synthetic_api_error(event)
    || event.pointer(ET::MESSAGE_MODEL_POINTER).and_then(Value::as_str) == Some(SYNTHETIC_MODEL)
  {
    return false;
  }
  event.get("type").and_then(Value::as_str) == Some(ET::ASSISTANT)
    && event.pointer(ET::MESSAGE_CONTENT_POINTER).and_then(Value::as_array).is_some_and(|blocks| {
      blocks.iter().any(|block| match block.get("type").and_then(Value::as_str) {
        Some("text") => {
          block.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
        }
        Some(ET::TOOL_USE) => true,
        _ => false,
      })
    })
}

/// Whether a run's pool has a member other than `failed_backend` that could take the input. Such a failure fails over
/// to that member, as the pool's failover does, and the input does not rerun on the same backend first.
pub(crate) fn has_other_failover_member(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  review: bool,
  failed_backend: &str,
) -> anyhow::Result<bool> {
  let Some(pool_id) = spawner_backends::failover_pool_id(cfg, meta, review, failed_backend)? else {
    return Ok(false);
  };
  Ok(cfg.backends.pool(&pool_id).is_some_and(|pool| {
    pool.members.iter().any(|member| member.backend.as_str() != failed_backend)
  }))
}

/// Whether a turn's error text and launch verdict mark a spent quota. A refused launch carries its own verdict; any
/// other error counts only when the shared member-failure classification sorts it as a quota failure.
pub(crate) fn is_quota_end(message: &str, quota_exhausted: Option<bool>) -> bool {
  classify_member_failure(message, quota_exhausted) == MemberFailure::Quota
}

/// The error text an input shows after its automatic retries ran out: the original text and a note that they ran.
pub(crate) fn exhausted_message(message: &str) -> String {
  format!("{message}\n\n(automatic retries ran out after {MAX_AUTOMATIC_RETRIES} attempts)")
}

/// The session notice of one automatic retry: the backend, the reset it waits out and the retry's number.
pub(crate) fn retry_notice(backend: &str, reset: Duration, attempt: usize) -> String {
  format!(
    "{backend} rate limited, retrying automatically in {} s (retry {attempt}/{MAX_AUTOMATIC_RETRIES})",
    reset.as_secs()
  )
}

/// The session notice of one temporary retry: the backend and the retry's number.
pub(crate) fn temporary_retry_notice(backend: &str, attempt: usize) -> String {
  format!(
    "{backend} temporarily unavailable, retrying automatically in {} s (retry {attempt}/{MAX_TEMPORARY_RETRIES})",
    TEMPORARY_RETRY_BACKOFF.as_secs()
  )
}

/// The command-progress event posted to a session before an automatic or temporary retry sleeps.
pub(crate) fn progress_event(notice: String) -> Value {
  json!({
    "type": ET::SYSTEM,
    "subtype": ET::COMMAND_PROGRESS,
    "content": notice,
  })
}

/// A failed manager attempt's error event, held back until the attempt's end decides whether the input reruns.
pub(crate) struct RetryCandidate {
  pub event: Value,
  pub message: String,
  pub delay: Duration,
  /// A temporary failure reruns on the same backend, unlike a stated reset that the turn waits out.
  pub temporary: bool,
}

/// Per-attempt retry state for a manager turn, deciding whether events or failures hold back for a rerun.
pub(crate) struct TurnAttemptRetry {
  pub candidate: Option<RetryCandidate>,
  pub held_api_error_events: Vec<Value>,
  pub attempt_output: bool,
  pub has_other_member: bool,
}

impl TurnAttemptRetry {
  pub(crate) fn new(
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    option_id: &str,
  ) -> anyhow::Result<Self> {
    Ok(Self {
      candidate: None,
      held_api_error_events: Vec::new(),
      attempt_output: false,
      has_other_member: has_other_failover_member(cfg, meta, false, option_id)?,
    })
  }

  /// Tracks real output and returns `true` when `event` is a synthetic API error that must wait until attempt end.
  pub(crate) fn observe_stream_event(&mut self, event: &Value, has_failure_message: bool) -> bool {
    if is_output_event(event) {
      self.attempt_output = true;
    }
    if !has_failure_message && is_synthetic_api_error(event) {
      self.held_api_error_events.push(event.clone());
      return true;
    }
    false
  }

  /// Holds a retryable failure candidate, or returns `Some(message)` when the failure must pass through immediately.
  pub(crate) fn classify_failure(
    &mut self,
    event: &Value,
    message: String,
    retry_after: Option<Duration>,
    temporary_retries: usize,
  ) -> Option<String> {
    if let Some(delay) = retry_after {
      self.candidate =
        Some(RetryCandidate { event: event.clone(), message, delay, temporary: false });
      return None;
    }
    // The test the finish recorder's member switch applies: a temporary failure that records no member out switches
    // nothing, so only a rerun here serves it.
    let fails_over = self.has_other_member && classify_member_failure(&message, None).records_out();
    if is_temporary_failure(event, &message)
      && retries_temporary_failure(temporary_retries, self.attempt_output, fails_over)
    {
      self.candidate = Some(RetryCandidate {
        event: event.clone(),
        message,
        delay: TEMPORARY_RETRY_BACKOFF,
        temporary: true,
      });
      return None;
    }
    self.candidate = None;
    Some(message)
  }

  /// Returns `(delay, progress_event)` and advances the matching counter when the finished attempt should rerun.
  pub(crate) fn take_retry_step(
    &mut self,
    exit_code: i32,
    backend_type: &str,
    automatic_retries: &mut usize,
    temporary_retries: &mut usize,
  ) -> Option<(Duration, Value)> {
    let candidate = self.candidate.as_ref()?;
    if exit_code == 0 || (candidate.temporary && self.attempt_output) {
      return None;
    }
    let candidate = self.candidate.take()?;
    let notice = if candidate.temporary {
      *temporary_retries += 1;
      temporary_retry_notice(backend_type, *temporary_retries)
    } else {
      *automatic_retries += 1;
      retry_notice(backend_type, candidate.delay, *automatic_retries)
    };
    Some((candidate.delay, progress_event(notice)))
  }

  /// Classifies a process-launch error when no stream event supplied its failure, then plans the attempt retry.
  pub(crate) fn take_launch_error_retry_step(
    &mut self,
    message: &str,
    backend_type: &str,
    automatic_retries: &mut usize,
    temporary_retries: &mut usize,
  ) -> Option<(Duration, Value)> {
    if self.candidate.is_none() {
      self.classify_failure(&Value::Null, message.to_string(), None, *temporary_retries);
    }
    self.take_retry_step(-1, backend_type, automatic_retries, temporary_retries)
  }

  /// Chooses the attempt retry step from a completed process or its launch error.
  pub(crate) fn take_process_retry_step(
    &mut self,
    outcome: &anyhow::Result<RunOutcome>,
    backend_type: &str,
    automatic_retries: &mut usize,
    temporary_retries: &mut usize,
  ) -> Option<(Duration, Value)> {
    match outcome {
      Ok(outcome) => self.take_retry_step(
        outcome.exit_code.unwrap_or(-1),
        backend_type,
        automatic_retries,
        temporary_retries,
      ),
      Err(error) => self.take_launch_error_retry_step(
        &error.to_string(),
        backend_type,
        automatic_retries,
        temporary_retries,
      ),
    }
  }

  /// Observes a stream event for `watch`, terminating `runner` if the watch requests a relay point.
  pub(crate) async fn observe_watch(
    runner: &AgentRunner,
    watch: Option<&mut (dyn LaunchWatch + '_)>,
    event: &Value,
  ) -> anyhow::Result<()> {
    if let Some(watch) = watch
      && watch.observe(event)
    {
      runner.terminate().await?;
    }
    Ok(())
  }
}

/// Rotates a preassigned Claude session id in `backend_kwargs` before a rerun and updates `thread` metadata.
pub(crate) fn rotate_preassigned_session_id(
  backend_kwargs: &mut Map<String, Value>,
  features: &FeatureContext,
  backend_type: Option<&str>,
  thread: &Mutex<ThreadMetadata>,
) -> anyhow::Result<()> {
  if !backend_kwargs.contains_key(CLAUDE_SESSION_ID_FIELD) {
    return Ok(());
  }
  let fresh_id = Uuid::new_v4().to_string();
  backend_kwargs.insert(CLAUDE_SESSION_ID_FIELD.to_string(), json!(fresh_id));
  if let Some(backend_type) = backend_type {
    let lifecycle = features.hooks.lifecycle_for(backend_type)?;
    lifecycle.assign_thread_native_id(
      &mut thread.lock().expect("thread metadata mutex is not poisoned"),
      Some(&fresh_id),
    );
  }
  Ok(())
}

/// Updates `produced_output` if `event` carries real assistant output.
pub(crate) fn record_output_if_any(produced_output: &AtomicBool, event: &Value) {
  if is_output_event(event) {
    produced_output.store(true, Ordering::Release);
  }
}

/// Clears `produced_output` and `failure_messages` before a worker process attempt runs.
pub(crate) fn reset_worker_attempt(
  produced_output: &AtomicBool,
  failure_messages: &Mutex<Vec<String>>,
) {
  produced_output.store(false, Ordering::Release);
  failure_messages.lock().expect("failure message mutex is not poisoned").clear();
}

/// [`has_other_failover_member`] for a worker run. A run without session metadata or a backend option has no pool.
fn worker_has_other_member(
  cfg: &CharlieBotConfig,
  meta: Option<&Mutex<SessionMetadata>>,
  review: bool,
  option_id: Option<&str>,
) -> anyhow::Result<bool> {
  let (Some(meta), Some(option_id)) = (meta, option_id) else {
    return Ok(false);
  };
  let meta = meta.lock().expect("the session metadata mutex is not poisoned").clone();
  has_other_failover_member(cfg, &meta, review, option_id)
}

/// Whether a run of `run_kind` on `option_id` waits a rate limit out on its own session: its pool has no other member
/// that could take its input. A manager turn never does — its session's next message waits behind the turn. A run
/// without session metadata has no pool to fail over from, so it waits alone too.
pub(crate) fn waits_alone(
  cfg: &CharlieBotConfig,
  meta: Option<&Mutex<SessionMetadata>>,
  run_kind: RunKind,
  option_id: &str,
) -> anyhow::Result<bool> {
  if run_kind == RunKind::ManagerTurn {
    return Ok(false);
  }
  Ok(!worker_has_other_member(cfg, meta, run_kind == RunKind::Review, Some(option_id))?)
}

/// Whether a worker run's temporary failure should rerun on `option_id`, returning the `backend_type` notice label.
pub(crate) fn worker_temporary_retry_backend(
  cfg: &CharlieBotConfig,
  meta: &Mutex<SessionMetadata>,
  review: bool,
  option_id: &str,
  backend_type: &str,
  temporary_retries: usize,
  produced_output: &AtomicBool,
) -> anyhow::Result<Option<String>> {
  let other = worker_has_other_member(cfg, Some(meta), review, Some(option_id))?;
  let produced = produced_output.load(Ordering::Acquire);
  Ok(
    retries_temporary_failure(temporary_retries, produced, other).then(|| backend_type.to_string()),
  )
}

/// Retry attempt counters shared by worker process loops.
#[derive(Default)]
pub(crate) struct RetryCounters {
  pub automatic: usize,
  pub temporary: usize,
}

/// Worker configuration and metadata references needed to plan a retry after failure.
pub(crate) type WorkerScope<'a> = (
  &'a Arc<CharlieBotConfig>,
  &'a Arc<FeatureContext>,
  Option<&'a Mutex<SessionMetadata>>,
  &'a Arc<Mutex<ThreadMetadata>>,
  bool,
  Option<(&'a str, &'a str)>,
);

/// Applies the retry/sleep policy for a worker process failure. Returns `Some((notice, delay))` to rerun, or `None`
/// when the caller should surface the failure.
pub(crate) async fn plan_worker_retry(
  (temporary, failure, retry_after): (bool, MemberFailure, Option<Duration>),
  (cfg, features, meta, thread, review, option): WorkerScope<'_>,
  (produced_output, backend_kwargs, retries): (
    &AtomicBool,
    &mut Map<String, Value>,
    &mut RetryCounters,
  ),
) -> anyhow::Result<Option<(Option<Value>, Duration)>> {
  let (option_id, backend_type) = (option.map(|(id, _)| id), option.map(|(_, ty)| ty));
  if temporary
    && let (Some(option_id), Some(backend_type), Some(meta)) = (option_id, backend_type, meta)
    && let Some(backend) = worker_temporary_retry_backend(
      cfg,
      meta,
      review,
      option_id,
      backend_type,
      retries.temporary,
      produced_output,
    )?
  {
    retries.temporary += 1;
    rotate_preassigned_session_id(backend_kwargs, features, Some(backend_type), thread)?;
    let notice = temporary_retry_notice(&backend, retries.temporary);
    return Ok(Some((Some(progress_event(notice)), TEMPORARY_RETRY_BACKOFF)));
  }
  if failure == MemberFailure::Quota
    && let Some(delay) = retry_after
    && waits(retries.automatic, delay)
    && !worker_has_other_member(cfg, meta, review, option_id)?
  {
    retries.automatic += 1;
    rotate_preassigned_session_id(backend_kwargs, features, backend_type, thread)?;
    return Ok(Some((None, delay)));
  }
  Ok(None)
}

/// Finalizes a worker `QuotaExhaustedError` message after stated-reset retries are exhausted or inapplicable.
pub(crate) fn terminal_quota_message(automatic_retries: usize, message: &str) -> String {
  if automatic_retries == MAX_AUTOMATIC_RETRIES {
    exhausted_message(message)
  } else {
    message.to_string()
  }
}

#[cfg(test)]
mod tests {
  use super::{is_output_event, is_quota_end, is_temporary_failure};
  use serde_json::json;

  /// The quota verdict of one turn: a spent quota switches members, and a temporary failure does not.
  #[test]
  fn a_temporary_failure_is_not_a_quota_end() {
    assert!(is_quota_end("API Error: 402 Insufficient Balance", None));
    assert!(is_quota_end(
      "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance",
      None
    ));
    assert!(is_quota_end("Claude account pool has no available account", Some(true)));
    assert!(!is_quota_end("500 Internal Server Error: quota exhausted", None));
    assert!(!is_quota_end("at capacity; service unavailable", None));
    assert!(!is_quota_end("at capacity", Some(false)));
    // Antigravity's exit-0 credits warning is the same spent quota, banner or not.
    assert!(is_quota_end("⚠ Your AI credits balance is too low to continue.", None));
    assert!(is_quota_end("Your AI credits balance is too low to continue.", None));
  }

  /// A temporary gateway failure reruns; a spent quota and a request error fail fast.
  #[test]
  fn only_a_temporary_gateway_failure_is_retried_in_place() {
    let no_status = json!({"type": "error"});
    let litellm = "litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is unavailable";
    assert!(is_temporary_failure(&no_status, litellm));
    assert!(is_temporary_failure(&json!({"api_error_status": null}), litellm));
    assert!(is_temporary_failure(&json!({"api_error_status": 529}), "Internal server error"));
    assert!(!is_temporary_failure(&no_status, "API Error: 400 BadRequest: invalid model"));
    assert!(!is_temporary_failure(
      &json!({"api_error_status": 400}),
      "API Error: 400 litellm.BadRequestError: upstream reported Bad Gateway"
    ));
    assert!(!is_temporary_failure(&json!({"api_error_status": 429}), "rate limit exceeded"));
    assert!(!is_temporary_failure(&no_status, "API Error: 402 Insufficient Balance"));
  }

  /// Only assistant text with words and tool calls are output; synthetic API errors and thinking-only attempts are not.
  #[test]
  fn thinking_and_synthetic_api_errors_are_not_output() {
    let thinking = json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": "hm"}]}});
    let blank =
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "  "}]}});
    let synthetic_api_error = json!({
      "type": "assistant",
      "is_api_error_message": true,
      "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "API Error: ServiceUnavailableError"}]}
    });
    let synthetic_model = json!({
      "type": "assistant",
      "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "No response requested."}]}
    });
    let text =
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "hi"}]}});
    let tool =
      json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "send"}]}});
    assert!(!is_output_event(&thinking));
    assert!(!is_output_event(&blank));
    assert!(!is_output_event(&synthetic_api_error));
    assert!(!is_output_event(&synthetic_model));
    assert!(is_output_event(&text));
    assert!(is_output_event(&tool));
  }
}
