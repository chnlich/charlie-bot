//! Who sent a request: the user, a session's process with the access key, or an agent run with its token.
//! `caller::resolve_caller` decides which one, and every route reads the answer here.

use axum::response::Response;
use charliebot_compat::responses;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_store::{Store, TaskCaller, control_events};

/// The sender of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerIdentity {
  /// The user: the browser, or a command that runs outside every session.
  Operator,
  /// A process that the server started for this session and that sent the access key. It has the rights of the
  /// session's agent, and it names no run.
  Session { session_id: String },
  /// An agent run, named by its verified run token.
  Agent { claims: RunTokenClaims },
}

impl CallerIdentity {
  /// Whether the user sent the request.
  pub fn is_operator(&self) -> bool {
    match self {
      Self::Operator => true,
      Self::Session { .. } | Self::Agent { .. } => false,
    }
  }

  /// The session whose rights the request has, or `None` for the user's own request.
  pub fn session_id(&self) -> Option<&str> {
    match self {
      Self::Operator => None,
      Self::Session { session_id } => Some(session_id),
      Self::Agent { claims } => Some(&claims.session_id),
    }
  }

  /// The run that the request's token names. A session's call with the access key names none.
  pub fn claims(&self) -> Option<&RunTokenClaims> {
    match self {
      Self::Operator | Self::Session { .. } => None,
      Self::Agent { claims } => Some(claims),
    }
  }

  /// The refusal of a step that is the user's alone, for the 403 of the route that owns the step. `None` when the user
  /// sent the request. `step` opens the sentence (`run_token::user_step_refusal`).
  pub fn user_step_refusal(&self, step: &str) -> Option<String> {
    (!self.is_operator()).then(|| run_token::user_step_refusal(step))
  }

  /// The caller that the store judges a task create or change by.
  pub fn task_caller(&self) -> TaskCaller {
    match self.session_id() {
      Some(session_id) => TaskCaller::Agent { session_id: session_id.to_string() },
      None => TaskCaller::Operator,
    }
  }

  /// The context of one reply this caller sends: the request id a verified agent's send derives from `verb`,
  /// `target` and `text`, and the start time of the run it answers.
  ///
  /// A replay of the same send carries the same id, so the reply it already posted is found again instead of
  /// posted twice. A channel reply adds the thread it resolves to (`thread_entry::repeat_key`), which `target`, the
  /// sending session there, does not name. The operator caller carries neither value, and the reply path picks its own id and creation
  /// time.
  /// A session's call with the access key names no run, so it carries neither value either.
  #[allow(clippy::result_large_err)]
  pub fn reply_context(
    &self,
    store: &Store,
    verb: &str,
    target: &str,
    text: &str,
  ) -> Result<(Option<String>, Option<String>), Response> {
    let Some(claims) = self.claims() else {
      return Ok((None, None));
    };
    let run = store
      .read_run_sync(&claims.session_id, &claims.run_id)
      .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?
      .ok_or_else(|| {
        responses::internal_error("RuntimeError", "verified caller run disappeared".to_string())
      })?;
    let started_at =
      run.started_at.expect("a verified run has a start timestamp").to_isoformat_text();
    let request_id =
      control_events::derived_agent_send_request_id(&claims.run_id, verb, target, text);
    Ok((Some(request_id), Some(started_at)))
  }
}
