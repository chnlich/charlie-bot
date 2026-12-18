//! The `diag_client` lines of the interaction kinds: `switch`, `send` and `socket`. Each kind's body
//! struct and its log line live here; the route in `api.rs` reads the body and dispatches it.

use std::borrow::Cow;

use charliebot_compat::choices;
use charliebot_compat::extract;
use serde::Deserialize;

use crate::client_event_common::{EventKind, LogValue, MAX_TAB_ID_CHARS, MAX_TIMESTAMP_CHARS};
use crate::context_fields::CLIENT_EVENT_LOG_MESSAGE;

/// The point logs at most this many code points of a switch's `error`, truncated to the first
/// `MAX_ERROR_CHARS`.
pub const MAX_ERROR_CHARS: usize = 300;

/// The largest `stack` a switch carries: the first 2,000 code points of a render error's stack.
/// The check counts code points, as `MAX_ERROR_CHARS` does.
pub const MAX_STACK_CHARS: usize = 2000;

/// The switch phases the client reports. `first_for_you_row` is reported once per switch that mounts a For-you view,
/// when that view paints its first row (plan 5 of the For-you line; the client's `reportForYouFirstRow`).
const PHASES: &[&str] =
  &["started", "completed", "superseded", "failed", "render_error", "first_for_you_row"];

choices!(SwitchPhase = PHASES);

/// The switch body: the fields the switch telemetry reports today, plus the bootstrap's Resource
/// Timing. A cache-hit switch or the `started` phase has no Resource Timing entry and sends nulls.
/// The two generations are unsigned, so a negative one is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
  #[serde(deserialize_with = "SwitchPhase::text")]
  pub(crate) phase: String,
  from_session: Option<String>,
  to_session: String,
  pub(crate) generation: u64,
  pub(crate) winner_generation: Option<u64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  pub(crate) elapsed_ms: Option<i64>,
  pub(crate) error: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_STACK_CHARS, _>")]
  stack: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  pub(crate) request_start: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_start: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_end: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  transfer_size: Option<i64>,
  // The tab that sent the record and the session the page was bound to when it did. A page built
  // before these fields sends neither, and its record logs null.
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TAB_ID_CHARS, _>")]
  tab_id: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  bound_session: Option<String>,
}

/// The send body: one message send, from the click through the POST's response to the socket echo.
/// A refused POST gets no echo and sends a null `click_to_echo_ms`. `click_to_post_start_ms` is the
/// start of the POST attempt whose response the record reports; `click_to_response_ms` is that
/// response's time. A page built before the tab fields sends neither, and its record logs null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendBody {
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  request_id: String,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TAB_ID_CHARS, _>")]
  tab_id: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  bound_session: Option<String>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  click_to_post_start_ms: Option<i64>,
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
  // The tab and the session the page was bound to when the episode closed (a replay record: when
  // the replay completed). A page built before these fields sends neither, and its record logs null.
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TAB_ID_CHARS, _>")]
  tab_id: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  bound_session: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

pub(crate) fn log_switch(body: &SwitchBody, forwarded_for: &str) {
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
    tab_id = %LogValue::of(body.tab_id.as_deref()),
    bound_session = %LogValue::of(body.bound_session.as_deref()),
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

pub(crate) fn log_send(body: &SendBody, forwarded_for: &str) {
  tracing::info!(
    kind = EventKind::Send.as_str(),
    request_id = %body.request_id,
    tab_id = %LogValue::of(body.tab_id.as_deref()),
    bound_session = %LogValue::of(body.bound_session.as_deref()),
    click_to_post_start_ms = %LogValue::of_int(body.click_to_post_start_ms),
    click_to_response_ms = %LogValue::of_int(body.click_to_response_ms),
    click_to_echo_ms = %LogValue::of_int(body.click_to_echo_ms),
    retries = %body.retries,
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

pub(crate) fn log_socket(body: &SocketBody, forwarded_for: &str) {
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
    tab_id = %LogValue::of(body.tab_id.as_deref()),
    bound_session = %LogValue::of(body.bound_session.as_deref()),
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

/// `error` cut to its first `MAX_ERROR_CHARS` code points. The check borrows the validated string and inspects
/// only the first character past the limit before allocating the retained prefix.
pub fn cut_error<'a>(error: Option<&'a str>) -> Option<Cow<'a, str>> {
  error.map(|error| match error.char_indices().nth(MAX_ERROR_CHARS) {
    Some((end, _)) => Cow::Owned(error[..end].to_owned()),
    None => Cow::Borrowed(error),
  })
}
