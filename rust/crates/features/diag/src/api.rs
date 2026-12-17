//! The diag route: `POST /api/diag/client-events`, one validated client timing event per call,
//! logged as a single `diag_client` line carrying the event's `kind`, its fields and the browser's
//! `forwarded_for`. No session or state is consulted. The route answers `{"ok": true}`.
//!
//! The six kinds and their fields are the client's telemetry contract. `switch` carries the switch
//! phases plus the bootstrap's Resource Timing, and a `render_error` phase also carries the error's
//! stack. `send` carries one message send's click-to-response and click-to-echo waits. `socket`
//! carries a disconnect episode and one record per subscription's catch-up. `page_load` carries the
//! document's Navigation Timing with the open case, the first chat render and catch-up, and the
//! page's render-blocking and same-origin resource timings. `traffic` carries one tab's per-minute
//! received bytes by endpoint. `version_mismatch` carries the versions of a page and its peer that
//! disagree.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use charliebot_compat::choices;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::forwarded::first_address;
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_services::FeatureContext;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client_event_common::{EventKind, LogValue, MAX_TIMESTAMP_CHARS};
use crate::context_fields::CLIENT_EVENT_LOG_MESSAGE;
use crate::reload_events::{self, PageLoadBody, VersionMismatchBody};

/// The point logs at most this many code points of a switch's `error`, truncated to the first
/// `MAX_ERROR_CHARS`.
pub const MAX_ERROR_CHARS: usize = 300;

/// The largest `stack` a switch carries: the first 2,000 code points of a render error's stack.
/// The check counts code points, as `MAX_ERROR_CHARS` does.
pub const MAX_STACK_CHARS: usize = 2000;

/// The largest endpoint path one traffic row carries. The client folds the ids out of the path.
const MAX_ENDPOINT_CHARS: usize = 200;

/// The largest number of endpoint rows one traffic event carries. The client sends at most this
/// many, the heaviest first.
const MAX_TRAFFIC_ENDPOINTS: usize = 40;

/// The switch phases the client reports. `first_for_you_row` is reported once per switch that mounts a For-you view,
/// when that view paints its first row (plan 5 of the For-you line; the client's `reportForYouFirstRow`).
const PHASES: &[&str] =
  &["started", "completed", "superseded", "failed", "render_error", "first_for_you_row"];
const VISIBILITY_STATES: &[&str] = &["visible", "hidden", "prerender"];

choices!(SwitchPhase = PHASES);
choices!(VisibilityState = VISIBILITY_STATES);

/// One client event: the struct of its `kind`, read by [`read_event`]. A key that the struct does not declare refuses
/// the event.
pub(crate) enum ClientEventBody {
  Switch(SwitchBody),
  Send(SendBody),
  Socket(SocketBody),
  PageLoad(PageLoadBody),
  Traffic(TrafficBody),
  VersionMismatch(VersionMismatchBody),
}

/// The switch body: the fields the switch telemetry reports today, plus the bootstrap's Resource
/// Timing. A cache-hit switch or the `started` phase has no Resource Timing entry and sends nulls.
/// The two generations are unsigned, so a negative one is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
  #[serde(deserialize_with = "SwitchPhase::text")]
  phase: String,
  from_session: Option<String>,
  to_session: String,
  generation: u64,
  winner_generation: Option<u64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  elapsed_ms: Option<i64>,
  error: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_STACK_CHARS, _>")]
  stack: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  request_start: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_start: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_end: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  transfer_size: Option<i64>,
}

/// The send body: one message send, from the click through the POST's response to the socket echo.
/// A refused POST gets no echo and sends a null `click_to_echo_ms`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendBody {
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  request_id: String,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  click_to_response_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  click_to_echo_ms: Option<i64>,
  #[serde(deserialize_with = "extract::at_least::<0, _>")]
  retries: i64,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// The socket body, in two flavors. A disconnect episode runs from the disconnect through the
/// reconnect to the replay's `catchup_complete`. An episode the page leaves before its replay
/// finished sends nulls for the reconnect and catch-up fields. A subscription record reports one
/// replay's completion — the subscription number, the session it served and its bytes — and sends
/// nulls for the disconnect fields. The close's kind is its `close_code`: a switch keeps the socket
/// and rides a subscribe frame instead of closing it. `return_at` is the device time the page came
/// back, and null when the replay finished while the page was still hidden.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocketBody {
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  disconnect_at: Option<String>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  close_code: Option<i64>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  reconnect_at: Option<String>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  reconnect_count: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  subscription: Option<i64>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  session_id: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  catchup_at: Option<String>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  catchup_bytes: Option<i64>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  return_at: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// One traffic row: one endpoint's received bytes and request count over the event's window.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TrafficEndpoint {
  #[serde(deserialize_with = "extract::max_chars::<MAX_ENDPOINT_CHARS, _>")]
  endpoint: String,
  #[serde(deserialize_with = "extract::at_least::<0, _>")]
  transfer_size: i64,
  #[serde(deserialize_with = "extract::at_least::<1, _>")]
  count: i64,
}

/// The traffic body: one tab's received bytes over one window, grouped by endpoint. The client
/// flushes a window every minute through the page timer registry, so a hidden tab's window covers
/// the minutes it stayed hidden and `window_s` carries the seconds it observed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrafficBody {
  #[serde(deserialize_with = "extract::at_least::<1, _>")]
  window_s: i64,
  #[serde(deserialize_with = "extract::max_items::<MAX_TRAFFIC_ENDPOINTS, TrafficEndpoint, _>")]
  endpoints: Vec<TrafficEndpoint>,
  #[serde(deserialize_with = "VisibilityState::text")]
  visibility_state: String,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// The routes, with the feature context as their state. The path has one method.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route("/api/diag/client-events", post_only(post_client_event))
    .with_state(Arc::clone(features))
}

/// Whether a path is one of the diag routes, whatever the method. The server's trailing-slash redirect asks this of
/// the slash-toggled path.
pub fn matches(path: &str) -> bool {
  matches!(path, "/api/diag/client-events")
}

/// `POST /api/diag/client-events`: read and validate the event, log one `diag_client` line, answer `{"ok": true}`.
async fn post_client_event(
  State(_features): State<Arc<FeatureContext>>,
  headers: HeaderMap,
  body: Body,
) -> Response {
  let event = match read_event(&headers, body).await {
    Ok(event) => event,
    Err(response) => return *response,
  };
  event.log(&first_address(&headers));
  responses::json(StatusCode::OK, &json!({"ok": true}))
}

/// The envelope of one event: its `kind`, read before the rest of the body.
#[derive(Deserialize)]
struct Envelope {
  kind: EventKind,
}

/// Reads one event from a request body. The `kind` is read first, and the kind's struct then reads the rest of the
/// body. serde records a field's path only for a struct read from the top of the body. An internally tagged enum
/// buffers its fields, so a refusal inside one would lose the field's name and position.
async fn read_event(headers: &HeaderMap, body: Body) -> Result<ClientEventBody, Box<Response>> {
  let mut json = extract::read_json(headers, body).await?;
  let ValidatedJson(Envelope { kind }) = ValidatedJson::from_json(json.clone())?;
  // The `kind` belongs to the envelope, not to the struct it selects, which refuses undeclared keys.
  if let Some(object) = json.as_mut().and_then(Value::as_object_mut) {
    object.remove("kind");
  }
  Ok(match kind {
    EventKind::Switch => ClientEventBody::Switch(ValidatedJson::from_json(json)?.0),
    EventKind::Send => ClientEventBody::Send(ValidatedJson::from_json(json)?.0),
    EventKind::Socket => ClientEventBody::Socket(ValidatedJson::from_json(json)?.0),
    EventKind::PageLoad => ClientEventBody::PageLoad(ValidatedJson::from_json(json)?.0),
    EventKind::Traffic => ClientEventBody::Traffic(ValidatedJson::from_json(json)?.0),
    EventKind::VersionMismatch => {
      ClientEventBody::VersionMismatch(ValidatedJson::from_json(json)?.0)
    }
  })
}

impl ClientEventBody {
  /// The one `diag_client` line of the event's kind, its fields in declaration order and the browser's address last.
  fn log(&self, forwarded_for: &str) {
    match self {
      Self::Switch(body) => log_switch(body, forwarded_for),
      Self::Send(body) => log_send(body, forwarded_for),
      Self::Socket(body) => log_socket(body, forwarded_for),
      Self::PageLoad(body) => reload_events::log_page_load(body, forwarded_for),
      Self::Traffic(body) => log_traffic(body, forwarded_for),
      Self::VersionMismatch(body) => reload_events::log_version_mismatch(body, forwarded_for),
    }
  }
}

fn log_switch(body: &SwitchBody, forwarded_for: &str) {
  let error = cut_error(body.error.as_deref());
  // A stack's line breaks would split the event across log lines: each one logs as the two
  // characters `\n` or `\r`.
  let stack = body.stack.as_deref().map(|stack| stack.replace('\r', "\\r").replace('\n', "\\n"));
  tracing::info!(
    kind = EventKind::Switch.as_str(),
    phase = %body.phase,
    from_session = %LogValue::of(body.from_session.as_deref()),
    to_session = %body.to_session,
    generation = %body.generation,
    winner_generation = %LogValue::of_int(body.winner_generation),
    elapsed_ms = %LogValue::of_int(body.elapsed_ms),
    error = %LogValue::of(error.as_deref()),
    stack = %LogValue::of(stack.as_deref()),
    client_ts = %body.client_ts,
    request_start = %LogValue::of_int(body.request_start),
    response_start = %LogValue::of_int(body.response_start),
    response_end = %LogValue::of_int(body.response_end),
    transfer_size = %LogValue::of_int(body.transfer_size),
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

fn log_send(body: &SendBody, forwarded_for: &str) {
  tracing::info!(
    kind = EventKind::Send.as_str(),
    request_id = %body.request_id,
    click_to_response_ms = %LogValue::of_int(body.click_to_response_ms),
    click_to_echo_ms = %LogValue::of_int(body.click_to_echo_ms),
    retries = %body.retries,
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

fn log_socket(body: &SocketBody, forwarded_for: &str) {
  tracing::info!(
    kind = EventKind::Socket.as_str(),
    disconnect_at = %LogValue::of(body.disconnect_at.as_deref()),
    close_code = %LogValue::of_int(body.close_code),
    reconnect_at = %LogValue::of(body.reconnect_at.as_deref()),
    reconnect_count = %LogValue::of_int(body.reconnect_count),
    subscription = %LogValue::of_int(body.subscription),
    session_id = %LogValue::of(body.session_id.as_deref()),
    catchup_at = %LogValue::of(body.catchup_at.as_deref()),
    catchup_bytes = %LogValue::of_int(body.catchup_bytes),
    return_at = %LogValue::of(body.return_at.as_deref()),
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

fn log_traffic(body: &TrafficBody, forwarded_for: &str) {
  let endpoints = serde_json::to_value(&body.endpoints).expect("a traffic row list serializes");
  tracing::info!(
    kind = EventKind::Traffic.as_str(),
    window_s = %body.window_s,
    endpoints = %endpoints,
    visibility_state = %body.visibility_state,
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

/// `error` cut to its first `MAX_ERROR_CHARS` code points. The check borrows the validated string and inspects
/// only the first character past the limit before allocating the retained prefix.
pub fn cut_error<'a>(error: Option<&'a str>) -> Option<std::borrow::Cow<'a, str>> {
  use std::borrow::Cow;
  error.map(|error| match error.char_indices().nth(MAX_ERROR_CHARS) {
    Some((end, _)) => Cow::Owned(error[..end].to_owned()),
    None => Cow::Borrowed(error),
  })
}

#[cfg(test)]
mod tests {
  use std::fmt;
  use std::sync::{Arc, Mutex};

  use axum::body::to_bytes;
  use axum::http::{HeaderValue, header};
  use charliebot_core::test_support::{EventSink, install_events};
  use serde_json::{Value, json};
  use tracing::Event;
  use tracing::field::{Field as TracingField, Visit};

  use super::*;

  /// The base body of each kind, every field set.
  fn base_body(kind: EventKind) -> Value {
    match kind {
      EventKind::Switch => json!({
        "kind": kind.as_str(),
        "phase": "completed",
        "from_session": "session-a",
        "to_session": "session-b",
        "generation": 3,
        "winner_generation": 2,
        "elapsed_ms": 1500,
        "error": null,
        "client_ts": "2026-02-13T10:00:00Z",
        "request_start": 100,
        "response_start": 400,
        "response_end": 1500,
        "transfer_size": 26592,
      }),
      EventKind::Send => json!({
        "kind": kind.as_str(),
        "request_id": "0f0e1d2c-3b4a-5968-7789-aabbccddeeff",
        "click_to_response_ms": 300,
        "click_to_echo_ms": 620,
        "retries": 1,
        "client_ts": "2026-02-13T10:00:00Z",
      }),
      EventKind::Socket => json!({
        "kind": kind.as_str(),
        "disconnect_at": "2026-02-13T09:59:00Z",
        "close_code": 1006,
        "reconnect_at": "2026-02-13T09:59:02Z",
        "reconnect_count": 1,
        "catchup_at": "2026-02-13T09:59:03Z",
        "catchup_bytes": 80860,
        "return_at": "2026-02-13T09:59:02Z",
        "client_ts": "2026-02-13T09:59:03Z",
      }),
      EventKind::PageLoad => json!({
        "kind": kind.as_str(),
        "response_end_ms": 33000,
        "dom_content_loaded_ms": 34500,
        "transfer_size": 415115,
        "cause": "bootstrap_failure",
        "navigation_type": "navigate",
        "was_discarded": false,
        "tab_id": "tab-test-1",
        "page_version": "v1",
        "peer_version": "v2",
        "script_path": "/static/js/usage.js",
        "newest_message_ms": 1200,
        "current_ms": 1900,
        "return_ms": 1500,
        "open_case": "A",
        "content_source": "network",
        "offline_shell": false,
        "render_blocking": [{
          "url": "https://cdn.jsdelivr.net/npm/marked/marked.min.js",
          "start_ms": 400,
          "response_end_ms": 900,
          "transfer_size": 2500,
          "encoded_body_size": 2500,
        }],
        "same_origin": [{
          "url": "https://page.example/",
          "request_start_ms": 0,
          "response_start_ms": 300,
          "response_end_ms": 1300,
          "encoded_body_size": 12500,
        }],
        "client_ts": "2026-02-13T10:00:00Z",
      }),
      EventKind::VersionMismatch => json!({
        "kind": kind.as_str(),
        "tab_id": "tab-test-1",
        "cause": "feature_version",
        "page_version": "v1",
        "peer_version": "v2",
        "script_path": "/static/js/usage.js",
        "client_ts": "2026-02-13T10:00:00Z",
      }),
      EventKind::Traffic => json!({
        "kind": kind.as_str(),
        "window_s": 60,
        "endpoints": [
          {"endpoint": "/api/sessions/{id}/", "transfer_size": 113004, "count": 1},
          {"endpoint": "/api/concurrency/now", "transfer_size": 365, "count": 12},
        ],
        "visibility_state": "visible",
        "client_ts": "2026-02-13T10:00:00Z",
      }),
    }
  }

  /// The kind a validated body holds.
  fn kind_of(event: &ClientEventBody) -> EventKind {
    match event {
      ClientEventBody::Switch(_) => EventKind::Switch,
      ClientEventBody::Send(_) => EventKind::Send,
      ClientEventBody::Socket(_) => EventKind::Socket,
      ClientEventBody::PageLoad(_) => EventKind::PageLoad,
      ClientEventBody::Traffic(_) => EventKind::Traffic,
      ClientEventBody::VersionMismatch(_) => EventKind::VersionMismatch,
    }
  }

  /// The switch body a validated switch event holds.
  fn switch_of(event: ClientEventBody) -> SwitchBody {
    let ClientEventBody::Switch(switch) = event else {
      panic!("the body is a switch");
    };
    switch
  }

  /// The route's reader on one JSON request body: the event it accepts, or the response it refuses it with.
  async fn read(body: Value) -> Result<ClientEventBody, Box<Response>> {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    read_event(&headers, Body::from(body.to_string())).await
  }

  /// The event a body is accepted as; panics when the route refuses it.
  async fn accepted(body: Value) -> ClientEventBody {
    read(body).await.unwrap_or_else(|_| panic!("the body is refused"))
  }

  /// The status and the first `detail` entry of the 422 a body is refused with; panics when the route accepts it.
  async fn refusal(body: Value) -> (StatusCode, Value) {
    let Err(response) = read(body).await else {
      panic!("the body is accepted");
    };
    let response = *response;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the refusal body reads");
    let detail: Value = serde_json::from_slice(&bytes).expect("the refusal is JSON");
    (status, detail["detail"][0].clone())
  }

  /// Asserts that the route refuses a body with a 422 whose first entry has this `type` and `loc`, and a `msg` that
  /// names the failure.
  async fn assert_refused(body: Value, kind: &str, loc: Value) {
    let (status, entry) = refusal(body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{entry}");
    assert_eq!(entry["type"], kind, "{entry}");
    assert_eq!(entry["loc"], loc, "{entry}");
    assert!(
      entry["msg"].as_str().is_some_and(|msg| !msg.is_empty()),
      "the entry names its failure: {entry}"
    );
  }

  // ---------------------------------------------------------------------------
  // Validation: the kind selects the body, and each kind validates to its fields
  // ---------------------------------------------------------------------------

  #[tokio::test]
  async fn each_kind_selects_its_body_and_validates() {
    for kind in [
      EventKind::Switch,
      EventKind::Send,
      EventKind::Socket,
      EventKind::PageLoad,
      EventKind::Traffic,
      EventKind::VersionMismatch,
    ] {
      assert_eq!(kind_of(&accepted(base_body(kind)).await), kind);
    }
  }

  #[tokio::test]
  async fn an_unknown_kind_is_refused_at_the_kind() {
    let mut body = base_body(EventKind::Switch);
    body["kind"] = json!("cancelled");
    assert_refused(body, "value_error", json!(["body", "kind"])).await;
  }

  #[tokio::test]
  async fn a_missing_client_ts_is_refused_at_its_name() {
    let mut body = base_body(EventKind::Switch);
    body.as_object_mut().unwrap().remove("client_ts");
    assert_refused(body, "missing", json!(["body", "client_ts"])).await;
  }

  #[tokio::test]
  async fn an_extra_key_is_forbidden_by_the_kind_model() {
    let mut body = base_body(EventKind::Send);
    body["stale"] = json!(true);
    assert_refused(body, "extra_forbidden", json!(["body", "stale"])).await;
  }

  #[tokio::test]
  async fn a_version_mismatch_forbids_an_extra_key() {
    let mut body = base_body(EventKind::VersionMismatch);
    body["navigation_type"] = json!("reload");
    assert_refused(body, "extra_forbidden", json!(["body", "navigation_type"])).await;
  }

  #[tokio::test]
  async fn a_version_mismatch_refuses_a_cause_outside_its_two_values() {
    let mut body = base_body(EventKind::VersionMismatch);
    body["cause"] = json!("protocol_reload");
    assert_refused(body, "value_error", json!(["body", "cause"])).await;
  }

  #[tokio::test]
  async fn a_version_mismatch_logs_its_versions_and_script_path() {
    let event = logged_event(base_body(EventKind::VersionMismatch)).await;
    assert_eq!(field(&event, "kind"), "version_mismatch");
    assert_eq!(field(&event, "tab_id"), "tab-test-1");
    assert_eq!(field(&event, "cause"), "feature_version");
    assert_eq!(field(&event, "page_version"), "v1");
    assert_eq!(field(&event, "peer_version"), "v2");
    assert_eq!(field(&event, "script_path"), "/static/js/usage.js");
  }

  #[tokio::test]
  async fn the_switch_fields_validate_in_declaration_order() {
    accepted(base_body(EventKind::Switch)).await;
    let names: Vec<String> =
      logged_event(base_body(EventKind::Switch)).await.into_iter().map(|(name, _)| name).collect();
    assert_eq!(
      names,
      [
        "kind",
        "phase",
        "from_session",
        "to_session",
        "generation",
        "winner_generation",
        "elapsed_ms",
        "error",
        "stack",
        "client_ts",
        "request_start",
        "response_start",
        "response_end",
        "transfer_size",
        "forwarded_for",
        "message",
      ]
    );
  }

  #[tokio::test]
  async fn a_started_switch_without_resource_timing_and_null_fields_validates() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("started");
    body["winner_generation"] = json!(null);
    body["elapsed_ms"] = json!(0);
    for name in ["request_start", "response_start", "response_end", "transfer_size"] {
      body[name] = json!(null);
    }
    let switch = switch_of(accepted(body).await);
    assert_eq!(switch.request_start, None, "an explicit null optional stays null");
    assert_eq!(switch.winner_generation, None);
    assert_eq!(switch.elapsed_ms, Some(0));
  }

  /// The body the client sent for a For-you first row, copied from a request the server refused with 422 before the
  /// phase was listed (the 2026-11-27 capture, `phase` the only failing field).
  #[tokio::test]
  async fn a_for_you_first_row_switch_body_validates() {
    let body = json!({
      "kind": "switch",
      "client_ts": "2026-11-27T15:09:46.596Z",
      "phase": "first_for_you_row",
      "from_session": null,
      "to_session": "aa1164c5-5294-526e-8235-b39f89219f44",
      "generation": 1,
      "winner_generation": null,
      "elapsed_ms": 9,
      "error": null,
      "request_start": 43,
      "response_start": 45,
      "response_end": 46,
      "transfer_size": 0,
    });
    let switch = switch_of(accepted(body).await);
    assert_eq!(switch.phase, "first_for_you_row");
  }

  #[tokio::test]
  async fn a_switch_phase_outside_the_list_is_still_refused() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("first_row");
    assert_refused(body, "value_error", json!(["body", "phase"])).await;
  }

  #[tokio::test]
  async fn a_negative_elapsed_ms_violates_its_ge_bound() {
    let mut body = base_body(EventKind::Switch);
    body["elapsed_ms"] = json!(-1);
    assert_refused(body, "value_error", json!(["body", "elapsed_ms"])).await;
  }

  #[tokio::test]
  async fn a_socket_cause_is_refused_and_an_unknown_page_load_cause_is_refused() {
    // The socket record has no cause: the close code says what closed it, so a body that names one is refused
    // as a field the model does not declare.
    let mut socket = base_body(EventKind::Socket);
    socket["cause"] = json!("deploy");
    assert_refused(socket, "extra_forbidden", json!(["body", "cause"])).await;

    let mut socket = base_body(EventKind::Socket);
    socket["cause"] = json!("switch");
    assert_refused(socket, "extra_forbidden", json!(["body", "cause"])).await;

    let mut page_load = base_body(EventKind::PageLoad);
    page_load["cause"] = json!("crash");
    assert_refused(page_load, "value_error", json!(["body", "cause"])).await;
  }

  #[tokio::test]
  async fn a_traffic_endpoint_row_validates_as_the_nested_model() {
    let mut body = base_body(EventKind::Traffic);
    body["endpoints"] = json!([{"endpoint": "/api/sessions/{id}/", "transfer_size": 113004}]);
    assert_refused(body, "missing", json!(["body", "endpoints", 0, "count"])).await;
  }

  #[tokio::test]
  async fn a_traffic_event_over_forty_endpoints_is_too_long() {
    let mut body = base_body(EventKind::Traffic);
    body["endpoints"] = json!(
      (0..41)
        .map(|index| json!({"endpoint": format!("/api/p{index}"), "transfer_size": 1, "count": 1}))
        .collect::<Vec<_>>()
    );
    assert_refused(body, "value_error", json!(["body", "endpoints"])).await;
  }

  #[tokio::test]
  async fn unsigned_values_above_i64_max_are_preserved() {
    let mut body = base_body(EventKind::Switch);
    body["generation"] = json!(i64::MAX as u64 + 1);
    body["winner_generation"] = json!(u64::MAX);
    let switch = switch_of(accepted(body.clone()).await);
    assert_eq!(switch.generation, i64::MAX as u64 + 1);
    assert_eq!(switch.winner_generation, Some(u64::MAX));
    assert!(switch.error.is_none());
    let event = logged_event(body).await;
    assert_eq!(field(&event, "generation"), "9223372036854775808");
    assert_eq!(field(&event, "winner_generation"), "18446744073709551615");
  }

  #[tokio::test]
  async fn a_page_load_without_a_session_validates_with_null_case_source_and_timings() {
    let mut page_load = base_body(EventKind::PageLoad);
    page_load["newest_message_ms"] = Value::Null;
    page_load["current_ms"] = Value::Null;
    page_load["open_case"] = Value::Null;
    page_load["content_source"] = Value::Null;
    accepted(page_load).await;
  }

  #[tokio::test]
  async fn an_unknown_open_case_is_refused_at_the_field() {
    let mut page_load = base_body(EventKind::PageLoad);
    page_load["open_case"] = json!("D");
    assert_refused(page_load, "value_error", json!(["body", "open_case"])).await;
  }

  #[tokio::test]
  async fn a_render_blocking_row_without_a_url_is_a_missing_field() {
    let mut page_load = base_body(EventKind::PageLoad);
    page_load["render_blocking"][0].as_object_mut().expect("a row").remove("url");
    assert_refused(page_load, "missing", json!(["body", "render_blocking", 0, "url"])).await;
  }

  #[test]
  fn a_long_error_is_cut_to_its_first_300_code_points() {
    // 350 code points, the last 50 beyond the basic multilingual plane, so the cut counts characters, not bytes.
    let long = "é".to_string() + &"𐍈".repeat(174) + &"x".repeat(175);
    assert_eq!(long.chars().count(), 350);
    let cut = cut_error(Some(&long)).expect("the error is over the limit");
    assert_eq!(cut.chars().count(), MAX_ERROR_CHARS);
    assert_eq!(cut, long.chars().take(MAX_ERROR_CHARS).collect::<String>());
    let short = cut_error(Some("short diagnostic")).expect("the error is present");
    assert!(matches!(short, std::borrow::Cow::Borrowed(_)));
  }

  // ---------------------------------------------------------------------------
  // The diag_client log line: one line per kind, its fields and the forwarded address
  // ---------------------------------------------------------------------------

  /// The `(name, value)` pairs of one event, in the order the event records them.
  type Recorded = Vec<(String, String)>;

  #[derive(Default)]
  struct Visitor(Recorded);

  impl Visit for Visitor {
    fn record_str(&mut self, field: &TracingField, value: &str) {
      self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_i128(&mut self, field: &TracingField, value: i128) {
      self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &TracingField, value: u64) {
      self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_debug(&mut self, field: &TracingField, value: &dyn fmt::Debug) {
      self.0.push((field.name().to_string(), format!("{value:?}")));
    }
  }

  struct Capture(Arc<Mutex<Vec<Recorded>>>);

  impl EventSink for Capture {
    fn event(&self, event: &Event<'_>) {
      let mut visitor = Visitor::default();
      event.record(&mut visitor);
      self.0.lock().unwrap().push(visitor.0);
    }
  }

  /// Reads `body` through the route and returns the recorded `diag_client` event.
  async fn logged_event(body: Value) -> Recorded {
    let events = Arc::new(Mutex::new(Vec::new()));
    let _capture = install_events(Arc::new(Capture(Arc::clone(&events))));
    let event = accepted(body).await;
    event.log("100.64.0.8");
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1, "one diag_client event per call");
    assert_eq!(field(&events[0], "message"), "diag_client");
    events[0].clone()
  }

  fn field<'a>(event: &'a Recorded, name: &str) -> &'a str {
    event
      .iter()
      .find_map(|(field, value)| (field == name).then_some(value.as_str()))
      .unwrap_or_else(|| panic!("the diag_client event has no {name} field"))
  }

  #[tokio::test]
  async fn a_switch_event_logs_one_diag_client_line_with_its_fields_and_the_forwarded_address() {
    let event = logged_event(base_body(EventKind::Switch)).await;
    assert_eq!(field(&event, "kind"), EventKind::Switch.as_str());
    assert_eq!(field(&event, "phase"), "completed");
    assert_eq!(field(&event, "from_session"), "session-a");
    assert_eq!(field(&event, "to_session"), "session-b");
    assert_eq!(field(&event, "generation"), "3");
    assert_eq!(field(&event, "winner_generation"), "2");
    assert_eq!(field(&event, "elapsed_ms"), "1500");
    assert_eq!(field(&event, "error"), "null");
    assert_eq!(field(&event, "client_ts"), "2026-02-13T10:00:00Z");
    assert_eq!(field(&event, "request_start"), "100");
    assert_eq!(field(&event, "response_start"), "400");
    assert_eq!(field(&event, "response_end"), "1500");
    assert_eq!(field(&event, "transfer_size"), "26592");
    assert_eq!(field(&event, "forwarded_for"), "100.64.0.8");
  }

  #[tokio::test]
  async fn a_send_event_logs_one_diag_client_line_with_its_fields_and_the_forwarded_address() {
    let event = logged_event(base_body(EventKind::Send)).await;
    assert_eq!(field(&event, "kind"), EventKind::Send.as_str());
    assert_eq!(field(&event, "request_id"), "0f0e1d2c-3b4a-5968-7789-aabbccddeeff");
    assert_eq!(field(&event, "click_to_response_ms"), "300");
    assert_eq!(field(&event, "click_to_echo_ms"), "620");
    assert_eq!(field(&event, "retries"), "1");
    assert_eq!(field(&event, "client_ts"), "2026-02-13T10:00:00Z");
    assert_eq!(field(&event, "forwarded_for"), "100.64.0.8");
  }

  #[tokio::test]
  async fn a_socket_event_logs_one_diag_client_line_with_its_fields_and_the_forwarded_address() {
    let event = logged_event(base_body(EventKind::Socket)).await;
    assert_eq!(field(&event, "kind"), EventKind::Socket.as_str());
    assert_eq!(field(&event, "disconnect_at"), "2026-02-13T09:59:00Z");
    assert_eq!(field(&event, "close_code"), "1006");
    assert_eq!(field(&event, "return_at"), "2026-02-13T09:59:02Z");
    assert_eq!(field(&event, "reconnect_at"), "2026-02-13T09:59:02Z");
    assert_eq!(field(&event, "reconnect_count"), "1");
    assert_eq!(field(&event, "subscription"), "null", "the episode flavor names no subscription");
    assert_eq!(field(&event, "session_id"), "null");
    assert_eq!(field(&event, "catchup_at"), "2026-02-13T09:59:03Z");
    assert_eq!(field(&event, "catchup_bytes"), "80860");
    assert_eq!(field(&event, "client_ts"), "2026-02-13T09:59:03Z");
    assert_eq!(field(&event, "forwarded_for"), "100.64.0.8");
  }

  #[tokio::test]
  async fn a_subscription_catchup_logs_one_socket_line_without_disconnect_fields() {
    let event = logged_event(json!({
      "kind": EventKind::Socket.as_str(),
      "subscription": 3,
      "session_id": "session-b",
      "catchup_at": "2026-02-13T10:00:01Z",
      "catchup_bytes": 2048,
      "client_ts": "2026-02-13T10:00:01Z",
    }))
    .await;
    assert_eq!(field(&event, "kind"), EventKind::Socket.as_str());
    assert_eq!(
      field(&event, "disconnect_at"),
      "null",
      "a subscription record reports no disconnect"
    );
    assert_eq!(field(&event, "return_at"), "null");
    assert_eq!(field(&event, "reconnect_at"), "null");
    assert_eq!(field(&event, "subscription"), "3");
    assert_eq!(field(&event, "session_id"), "session-b");
    assert_eq!(field(&event, "catchup_bytes"), "2048");
  }

  #[tokio::test]
  async fn a_socket_episode_missing_its_disconnect_fields_still_validates() {
    let event = logged_event(json!({
      "kind": EventKind::Socket.as_str(),
      "disconnect_at": "2026-02-13T09:59:00Z",
      "close_code": 1006,
      "reconnect_at": null,
      "reconnect_count": null,
      "catchup_at": null,
      "catchup_bytes": null,
      "client_ts": "2026-02-13T09:59:00Z",
    }))
    .await;
    assert_eq!(field(&event, "reconnect_at"), "null");
    assert_eq!(field(&event, "catchup_bytes"), "null");
  }

  #[tokio::test]
  async fn a_page_load_event_logs_one_diag_client_line_with_its_fields_and_the_forwarded_address() {
    let event = logged_event(base_body(EventKind::PageLoad)).await;
    assert_eq!(field(&event, "kind"), EventKind::PageLoad.as_str());
    assert_eq!(field(&event, "response_end_ms"), "33000");
    assert_eq!(field(&event, "dom_content_loaded_ms"), "34500");
    assert_eq!(field(&event, "transfer_size"), "415115");
    assert_eq!(field(&event, "cause"), "bootstrap_failure");
    assert_eq!(field(&event, "tab_id"), "tab-test-1");
    assert_eq!(field(&event, "page_version"), "v1");
    assert_eq!(field(&event, "newest_message_ms"), "1200");
    assert_eq!(field(&event, "current_ms"), "1900");
    assert_eq!(field(&event, "return_ms"), "1500");
    assert_eq!(field(&event, "open_case"), "A");
    assert_eq!(field(&event, "content_source"), "network");
    assert_eq!(field(&event, "offline_shell"), "false");
    assert!(field(&event, "render_blocking").contains("marked.min.js"));
    assert!(field(&event, "same_origin").contains("page.example"));
    assert_eq!(field(&event, "client_ts"), "2026-02-13T10:00:00Z");
    assert_eq!(field(&event, "forwarded_for"), "100.64.0.8");
  }

  #[tokio::test]
  async fn a_traffic_event_logs_one_diag_client_line_with_its_rows_and_the_forwarded_address() {
    let event = logged_event(base_body(EventKind::Traffic)).await;
    assert_eq!(field(&event, "kind"), EventKind::Traffic.as_str());
    assert_eq!(field(&event, "window_s"), "60");
    assert_eq!(
      field(&event, "endpoints"),
      r#"[{"endpoint":"/api/sessions/{id}/","transfer_size":113004,"count":1},"#.to_string()
        + r#"{"endpoint":"/api/concurrency/now","transfer_size":365,"count":12}]"#
    );
    assert_eq!(field(&event, "visibility_state"), "visible");
    assert_eq!(field(&event, "client_ts"), "2026-02-13T10:00:00Z");
    assert_eq!(field(&event, "forwarded_for"), "100.64.0.8");
  }

  #[tokio::test]
  async fn a_started_switch_logs_null_resource_timing_and_a_null_error() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("started");
    body["winner_generation"] = json!(null);
    for name in ["request_start", "response_start", "response_end", "transfer_size"] {
      body[name] = json!(null);
    }
    let event = logged_event(body).await;
    assert_eq!(field(&event, "winner_generation"), "null");
    assert_eq!(field(&event, "request_start"), "null");
    assert_eq!(field(&event, "transfer_size"), "null");
    assert_eq!(field(&event, "error"), "null");
  }

  #[tokio::test]
  async fn a_for_you_first_row_logs_its_phase_and_elapsed_time() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("first_for_you_row");
    body["elapsed_ms"] = json!(534);
    let event = logged_event(body).await;
    assert_eq!(field(&event, "phase"), "first_for_you_row");
    assert_eq!(field(&event, "elapsed_ms"), "534");
  }

  #[tokio::test]
  async fn a_render_error_stack_is_logged_on_one_line() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("render_error");
    body["stack"] =
      json!("TypeError: boom\n    at paint (session-open.js:1:1)\r\n    at renderSessionView");
    let event = logged_event(body).await;
    assert_eq!(
      field(&event, "stack"),
      "TypeError: boom\\n    at paint (session-open.js:1:1)\\r\\n    at renderSessionView"
    );
  }

  #[tokio::test]
  async fn a_stack_of_max_chars_is_logged_and_one_more_is_refused() {
    let mut body = base_body(EventKind::Switch);
    body["phase"] = json!("render_error");
    body["stack"] = json!("é".repeat(MAX_STACK_CHARS));
    let event = logged_event(body).await;
    assert_eq!(field(&event, "stack").chars().count(), MAX_STACK_CHARS);

    let mut over = base_body(EventKind::Switch);
    over["stack"] = json!("é".repeat(MAX_STACK_CHARS + 1));
    assert_refused(over, "value_error", json!(["body", "stack"])).await;
  }

  #[tokio::test]
  async fn a_long_error_is_logged_cut_to_its_first_300_code_points() {
    let long = "é".to_string() + &"𐍈".repeat(174) + &"x".repeat(175);
    let mut body = base_body(EventKind::Switch);
    body["error"] = json!(long);
    let event = logged_event(body).await;
    assert_eq!(field(&event, "error").chars().count(), MAX_ERROR_CHARS);
  }

  // ---------------------------------------------------------------------------
  // The route: one path, one method.
  // ---------------------------------------------------------------------------

  #[test]
  fn the_route_matches_only_client_events() {
    assert!(matches("/api/diag/client-events"));
    assert!(!matches("/api/diag/switch-events"));
    assert!(!matches("/api/diag/client-events/"));
  }
}
