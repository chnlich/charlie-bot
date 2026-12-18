//! The `diag_client` line of the page lifecycle kind: a page's visibility change, its Page Lifecycle freeze and
//! resume, and a back/forward cache restore. The body struct and its log line live here; the route in `api.rs`
//! reads the body and dispatches it.

use charliebot_compat::choices;
use charliebot_compat::extract;
use serde::Deserialize;

use crate::client_event_common::{EventKind, LogValue, MAX_TAB_ID_CHARS, MAX_TIMESTAMP_CHARS};
use crate::context_fields::CLIENT_EVENT_LOG_MESSAGE;

/// The largest page build a lifecycle record carries: the static asset version the page was loaded with.
const MAX_PAGE_VERSION_CHARS: usize = 256;

/// The lifecycle events the client reports: `hidden` and `visible` are the tab's visibility changes, `freeze` and
/// `resume` the Page Lifecycle events, and `bfcache_restore` a page restored from the back/forward cache.
const LIFECYCLE_EVENTS: &[&str] = &["hidden", "visible", "freeze", "resume", "bfcache_restore"];

choices!(LifecycleEvent = LIFECYCLE_EVENTS);

/// The lifecycle body: one event of a page, with the tab it happened in, the session the page was bound to when it
/// happened (null on a page with no session) and the page's build.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageLifecycleBody {
  #[serde(deserialize_with = "LifecycleEvent::text")]
  event: String,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TAB_ID_CHARS, _>")]
  tab_id: String,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_TIMESTAMP_CHARS, _>")]
  bound_session: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_PAGE_VERSION_CHARS, _>")]
  page_version: String,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// The one `diag_client` line of a lifecycle event. The event's name is logged as `lifecycle`: a field named `event`
/// would name the log record in place of `diag_client`, and the readers match that message.
pub(crate) fn log_page_lifecycle(body: &PageLifecycleBody, forwarded_for: &str) {
  tracing::info!(
    kind = EventKind::PageLifecycle.as_str(),
    lifecycle = %body.event,
    tab_id = %body.tab_id,
    bound_session = %LogValue::of(body.bound_session.as_deref()),
    page_version = %body.page_version,
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}
