//! The colleague gate: which agent-work requests a read-only run may not make, and which thread-session wakes may start
//! a run. The session listener registers `ColleagueGate` at startup: it judges each run by its inputs and the threads
//! they concern, on every platform. A platform registers `WakeGate` when it admits thread wakes (Slack's colleague
//! admission).
//! With no gate registered, no chat input is read-only and every wake passes.

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_compat::responses;
use serde_json::json;

use crate::caller;
use crate::caller_identity::CallerIdentity;
use crate::hooks::FeatureContext;

/// Whether run `run_id` of `session_id` is read-only. Without a registered gate no run is.
pub async fn run_read_only(features: &FeatureContext, session_id: &str, run_id: &str) -> bool {
  match features.hooks.colleague_gate() {
    Some(gate) => gate.run_read_only(features, session_id, run_id).await,
    None => false,
  }
}

/// The 403 response for an agent-work request that the gate refuses, or None when the request may proceed.
pub async fn refuse_colleague_work(features: &FeatureContext, caller: &CallerIdentity) -> Option<Response> {
  let gate = features.hooks.colleague_gate()?;
  let detail = gate.refuse_agent_work(features, caller).await?;
  Some(responses::json(StatusCode::FORBIDDEN, &json!({ "detail": detail })))
}

/// The response that stops an agent-work request carrying `headers`: the refusal of a caller that does not verify, or the
/// gate's 403. None when the request may proceed.
pub async fn guard_agent_work(features: &FeatureContext, headers: &HeaderMap) -> Option<Response> {
  let caller = match caller::resolve_caller(headers, features) {
    Ok(caller) => caller,
    Err(response) => return Some(response),
  };
  refuse_colleague_work(features, &caller).await
}

/// Whether a wake of `session_id` by `label` may start a run. Without a registered wake gate every wake may start one.
pub async fn admits_wake(features: &FeatureContext, session_id: &str, label: &str) -> bool {
  match features.hooks.wake_gate() {
    Some(gate) => gate.admits_wake(features, session_id, label).await,
    None => true,
  }
}
