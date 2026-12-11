//! The colleague gate: which agent-work requests a read-only run may not make, and which thread-session wakes may start
//! a run. The session listener registers `ColleagueGate` at startup: it judges each run by its inputs and the threads
//! they concern, on every platform. A platform registers `WakeGate` when it admits thread wakes (Slack's colleague
//! admission).
//! With no gate registered, no chat input is read-only and every wake passes.

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_compat::responses;
use futures_util::future::BoxFuture;
use serde_json::json;

use crate::FeatureContext;
use crate::caller::{self, CallerIdentity};

/// The turn rule. Both methods run on every request and decide it.
pub trait ColleagueGate: Send + Sync {
  /// The refusal detail when `caller`'s request to start, queue or schedule agent work must be refused, or None when
  /// the request may proceed. An operator caller always proceeds.
  fn refuse_agent_work<'a>(
    &'a self,
    features: &'a FeatureContext,
    caller: &'a CallerIdentity,
  ) -> BoxFuture<'a, Option<&'static str>>;

  /// Whether run `run_id` of `session_id` is read-only: the run's requests to start, queue or schedule agent work are
  /// refused. This is the predicate `refuse_agent_work` applies to the run's own claims, read for the run as a whole, so
  /// a turn-end check and a refused request decide the same run the same way.
  fn run_read_only<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, bool>;
}

/// A platform's wake admission: whether a wake of `session_id` by the trigger `label` may start a run.
pub trait WakeGate: Send + Sync {
  fn admits_wake<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    label: &'a str,
  ) -> BoxFuture<'a, bool>;
}

/// Whether run `run_id` of `session_id` is read-only. Without a registered gate no run is.
pub async fn run_read_only(features: &FeatureContext, session_id: &str, run_id: &str) -> bool {
  match features.startup.get::<Arc<dyn ColleagueGate>>() {
    Some(gate) => gate.run_read_only(features, session_id, run_id).await,
    None => false,
  }
}

/// The 403 response for an agent-work request that the gate refuses, or None when the request may proceed.
pub async fn refuse_colleague_work(features: &FeatureContext, caller: &CallerIdentity) -> Option<Response> {
  let gate = features.startup.get::<Arc<dyn ColleagueGate>>()?;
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
  match features.startup.get::<Arc<dyn WakeGate>>() {
    Some(gate) => gate.admits_wake(features, session_id, label).await,
    None => true,
  }
}
