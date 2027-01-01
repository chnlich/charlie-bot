//! The in-memory retry bookkeeping of one refusal episode and the [`RefusalRetry`] controller over it.

use charliebot_core::event_types as ET;
use serde_json::{Map, Value, json};

use super::detect::{Refusal, refusal_of};

/// The retry bookkeeping of one refusal episode. In memory only; a restart rebuilds it through [`recover`].
#[derive(Clone, Debug, Default)]
pub(crate) struct RefusalRetryState {
  /// Same-model retries already launched. `MAX_REFUSAL_RETRIES` sends the next refusal to the fallback model.
  pub attempts: u8,
  /// The user message id of the episode's first refusal; the transcript fork truncates before it.
  pub first_refused_user_uuid: Option<String>,
  /// Whether the second retry's deterministic word substitution already rewrote the prompt.
  pub rewritten: bool,
  /// The fallback model the episode runs on once set; a refusal on it ends the turn.
  pub model_override: Option<String>,
  /// The prompt a fallback run sends instead of the run's own; `None` sends the original prompt.
  pub prompt_override: Option<String>,
  /// The session id the transcript fork created, once it exists.
  pub fork_resume_id: Option<String>,
}

/// The refusal-retry controller of one process loop. `supported` is the backend lifecycle's answer for the run's
/// option; every method is a no-op or `None` while it is false, so unsupported backends pay one branch per event.
pub(crate) struct RefusalRetry {
  pub(super) supported: bool,
  pub(super) state: RefusalRetryState,
  /// The conversation the transcript fork truncated, which the frontier fallback returns to.
  pub(super) pre_fork_session_id: Option<String>,
  /// The refusal the running attempt produced, cleared at each attempt's start.
  pub(super) refused: Option<Refusal>,
  /// The output flag of the attempt that has not reached its decision yet: a recovered run's dead attempt, or the
  /// attempt that just ended. The next [`RefusalRetry::plan_next`] consumes it.
  pub(super) pending_output: Option<bool>,
}

impl RefusalRetry {
  /// The controller of a run whose backend takes the refusal retry, or the disabled one.
  pub(crate) fn new(supported: bool) -> Self {
    Self {
      supported,
      state: RefusalRetryState::default(),
      pre_fork_session_id: None,
      refused: None,
      pending_output: None,
    }
  }

  /// The controller a re-attached run rebuilds from its rotated raw logs: the dead process's refusal decision is
  /// still owed, so `refused` and `pending_output` arrive pre-filled.
  pub(crate) fn recovered(
    supported: bool,
    state: RefusalRetryState,
    pre_fork_session_id: Option<String>,
    refused: Option<Refusal>,
    attempt_output: bool,
  ) -> Self {
    let mut retry = Self::new(supported);
    retry.state = state;
    retry.pre_fork_session_id = pre_fork_session_id;
    retry.refused = refused;
    retry.pending_output = Some(attempt_output);
    retry
  }

  /// A fresh controller for the next turn of the same run, keeping the backend's support answer.
  pub(crate) fn reset(&mut self) {
    *self = Self::new(self.supported);
  }

  #[cfg(test)]
  pub(crate) fn state(&self) -> &RefusalRetryState {
    &self.state
  }

  #[cfg(test)]
  pub(crate) fn state_mut(&mut self) -> &mut RefusalRetryState {
    &mut self.state
  }

  /// Whether the backend takes the refusal retry for this run.
  pub(crate) fn supported(&self) -> bool {
    self.supported
  }

  /// Whether the running attempt produced a refusal signal, including a recovered dead process's.
  pub(crate) fn attempt_refused(&self) -> bool {
    self.supported && self.refused.is_some()
  }

  /// Folds one stream event into the refusal watch. The first refusal signal of the attempt wins the episode's
  /// user-message id; later signals of the same attempt only fill fields the first left empty.
  pub(crate) fn observe(&mut self, event: &Value) {
    if !self.supported {
      return;
    }
    let Some(refusal) = refusal_of(event) else { return };
    match &mut self.refused {
      None => {
        if self.state.first_refused_user_uuid.is_none() {
          self.state.first_refused_user_uuid = refusal.refused_user_uuid.clone();
        }
        self.refused = Some(refusal);
      }
      Some(current) => current.fill_from(refusal),
    }
  }

  /// Records whether the attempt that has just ended produced output a rerun would repeat. A re-attached run notes
  /// the followed process's output on top of the dead scan's, so the flags accumulate within one attempt.
  pub(crate) fn note_attempt_output(&mut self, produced_output: bool) {
    self.pending_output = Some(self.pending_output.unwrap_or(false) || produced_output);
  }

  /// A new attempt begins: the previous attempt's refusal is consumed.
  pub(crate) fn begin_attempt(&mut self) {
    self.refused = None;
    self.pending_output = None;
  }

  /// The `command_progress` event of one refusal step, persisted so the run's event stream records the retry.
  pub(crate) fn progress_event(&self, notice: &str, model: Option<&str>) -> Value {
    let mut detail = Map::new();
    detail.insert("attempt".to_string(), json!(self.state.attempts));
    detail.insert("rewritten".to_string(), json!(self.state.rewritten));
    detail.insert("forked".to_string(), json!(self.state.fork_resume_id.is_some()));
    if let Some(model) = model {
      detail.insert("model".to_string(), json!(model));
    }
    if let Some(fork) = &self.state.fork_resume_id {
      detail.insert("fork_session_id".to_string(), json!(fork));
    }
    if let Some(pre) = &self.pre_fork_session_id {
      detail.insert("pre_fork_session_id".to_string(), json!(pre));
    }
    json!({
      "type": ET::SYSTEM,
      "subtype": ET::COMMAND_PROGRESS,
      "content": notice.to_string(),
      "refusal_retry": Value::Object(detail),
    })
  }
}
