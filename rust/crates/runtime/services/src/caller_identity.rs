//! The verified caller identity that structural routes resolve: an operator, or an agent bound to a verified run.

use axum::response::Response;
use charliebot_compat::responses;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_store::{Store, TaskCaller, control_events};

/// The caller of a structural route: an operator or an agent bound to a verified run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerIdentity {
  Operator { session_id: Option<String> },
  Agent { claims: RunTokenClaims },
}

impl CallerIdentity {
  /// Whether this caller is the operator.
  pub fn is_operator(&self) -> bool {
    matches!(self, Self::Operator { .. })
  }

  /// The operator's caller-session header or the session bound by an agent's token.
  pub fn session_id(&self) -> Option<&str> {
    match self {
      Self::Operator { session_id } => session_id.as_deref(),
      Self::Agent { claims } => Some(&claims.session_id),
    }
  }

  /// The verified run claims for an agent caller.
  pub fn claims(&self) -> Option<&RunTokenClaims> {
    match self {
      Self::Operator { .. } => None,
      Self::Agent { claims } => Some(claims),
    }
  }

  /// The task owner a request from this caller creates a task as: an agent's verified session, or the operator.
  pub fn task_caller(&self) -> TaskCaller {
    match self.claims() {
      Some(claims) => TaskCaller::Agent { session_id: claims.session_id.clone() },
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
