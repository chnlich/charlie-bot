//! The reload-line client events: the page-load fields that identify a navigation and the
//! `version_mismatch` event a page posts when it stays in place.

use charliebot_compat::choices;
use charliebot_compat::extract;
use serde::{Deserialize, Serialize};

use crate::client_event_common::{EventKind, LogValue, MAX_TAB_ID_CHARS, MAX_TIMESTAMP_CHARS};
use crate::context_fields::CLIENT_EVENT_LOG_MESSAGE;

/// The largest URL one page load's resource timing row carries.
const MAX_RESOURCE_URL_CHARS: usize = 2048;

/// The largest asset version or feature path one reload event carries.
const MAX_VERSION_CHARS: usize = 256;
const MAX_SCRIPT_PATH_CHARS: usize = 1024;
const MAX_PAGE_LOAD_RESOURCES: usize = 16;

const PAGE_LOAD_CAUSES: &[&str] = &[
  "open",
  "bootstrap_failure",
  "stale_asset",
  "feature_version",
  "protocol_reload",
  "user_update",
  "bfcache_version",
];
const VERSION_MISMATCH_CAUSES: &[&str] = &["stale_asset", "feature_version"];
const NAVIGATION_TYPES: &[&str] = &["navigate", "reload", "back_forward"];
const OPEN_CASES: &[&str] = &["A", "B", "C"];
const CONTENT_SOURCES: &[&str] = &["network", "stored"];

choices!(PageLoadCause = PAGE_LOAD_CAUSES);
choices!(VersionMismatchCause = VERSION_MISMATCH_CAUSES);
choices!(NavigationType = NAVIGATION_TYPES);
choices!(OpenCase = OPEN_CASES);
choices!(ContentSource = CONTENT_SOURCES);

/// One render-blocking file the page loaded from another origin: its Resource Timing in ms from
/// navigation start, and its body bytes. A null field is an entry the browser did not report.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderBlocking {
  #[serde(deserialize_with = "extract::max_chars::<MAX_RESOURCE_URL_CHARS, _>")]
  url: String,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  start_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_end_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  transfer_size: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  encoded_body_size: Option<i64>,
}

/// One same-origin resource timing of the page load: the document or a same-origin render-blocking
/// file. The link estimate reads its round trip and throughput.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SameOrigin {
  #[serde(deserialize_with = "extract::max_chars::<MAX_RESOURCE_URL_CHARS, _>")]
  url: String,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  request_start_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_start_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  response_end_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  encoded_body_size: Option<i64>,
}

/// The page-load body holds the document's Navigation Timing, once per page load. It carries the
/// cause the navigating path announced, the open case, and the timings of the first chat render
/// and the first catch-up. Beside those sit the page's render-blocking and same-origin resource
/// timings. `loaded_version` is the build the loaded page holds, and `page_version` the build the
/// navigating path left. `since_navigation_ms` is the time the record was made. The open case and
/// the content source are null on a page without a session; a page built before the version and
/// time fields sends none of them, and its record logs null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageLoadBody {
  #[serde(deserialize_with = "extract::at_least::<0, _>")]
  response_end_ms: i64,
  #[serde(deserialize_with = "extract::at_least::<0, _>")]
  dom_content_loaded_ms: i64,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  transfer_size: Option<i64>,
  #[serde(deserialize_with = "PageLoadCause::text")]
  cause: String,
  #[serde(default, deserialize_with = "NavigationType::nullable")]
  navigation_type: Option<String>,
  was_discarded: Option<bool>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TAB_ID_CHARS, _>")]
  tab_id: String,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_VERSION_CHARS, _>")]
  page_version: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_VERSION_CHARS, _>")]
  loaded_version: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_VERSION_CHARS, _>")]
  peer_version: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_SCRIPT_PATH_CHARS, _>")]
  script_path: Option<String>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  newest_message_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  current_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  return_ms: Option<i64>,
  #[serde(default, deserialize_with = "extract::at_least_or_null::<0, _>")]
  since_navigation_ms: Option<i64>,
  #[serde(default, deserialize_with = "OpenCase::nullable")]
  open_case: Option<String>,
  #[serde(default, deserialize_with = "ContentSource::nullable")]
  content_source: Option<String>,
  offline_shell: bool,
  #[serde(deserialize_with = "extract::max_items::<MAX_PAGE_LOAD_RESOURCES, RenderBlocking, _>")]
  render_blocking: Vec<RenderBlocking>,
  #[serde(deserialize_with = "extract::max_items::<MAX_PAGE_LOAD_RESOURCES, SameOrigin, _>")]
  same_origin: Vec<SameOrigin>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// The version-mismatch body: a mismatch the page handled without navigating.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionMismatchBody {
  #[serde(deserialize_with = "extract::max_chars::<MAX_TAB_ID_CHARS, _>")]
  tab_id: String,
  #[serde(deserialize_with = "VersionMismatchCause::text")]
  cause: String,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_VERSION_CHARS, _>")]
  page_version: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_VERSION_CHARS, _>")]
  peer_version: Option<String>,
  #[serde(default, deserialize_with = "extract::max_chars_or_null::<MAX_SCRIPT_PATH_CHARS, _>")]
  script_path: Option<String>,
  #[serde(deserialize_with = "extract::max_chars::<MAX_TIMESTAMP_CHARS, _>")]
  client_ts: String,
}

/// The one `diag_client` line of a page load, its reload context beside the timings the line already carried.
pub(crate) fn log_page_load(body: &PageLoadBody, forwarded_for: &str) {
  let render_blocking =
    serde_json::to_value(&body.render_blocking).expect("a resource list serializes");
  let same_origin = serde_json::to_value(&body.same_origin).expect("a resource list serializes");
  tracing::info!(
    kind = EventKind::PageLoad.as_str(),
    response_end_ms = %body.response_end_ms,
    dom_content_loaded_ms = %body.dom_content_loaded_ms,
    transfer_size = %LogValue::of_int(body.transfer_size),
    cause = %body.cause,
    navigation_type = %LogValue::of(body.navigation_type.as_deref()),
    was_discarded = %LogValue::of_bool(body.was_discarded),
    tab_id = %body.tab_id,
    page_version = %LogValue::of(body.page_version.as_deref()),
    loaded_version = %LogValue::of(body.loaded_version.as_deref()),
    peer_version = %LogValue::of(body.peer_version.as_deref()),
    script_path = %LogValue::of(body.script_path.as_deref()),
    newest_message_ms = %LogValue::of_int(body.newest_message_ms),
    current_ms = %LogValue::of_int(body.current_ms),
    return_ms = %LogValue::of_int(body.return_ms),
    since_navigation_ms = %LogValue::of_int(body.since_navigation_ms),
    open_case = %LogValue::of(body.open_case.as_deref()),
    content_source = %LogValue::of(body.content_source.as_deref()),
    offline_shell = %LogValue::Bool(body.offline_shell),
    render_blocking = %render_blocking,
    same_origin = %same_origin,
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

/// The one `diag_client` line of a mismatch that stayed in place.
pub(crate) fn log_version_mismatch(body: &VersionMismatchBody, forwarded_for: &str) {
  tracing::info!(
    kind = EventKind::VersionMismatch.as_str(),
    tab_id = %body.tab_id,
    cause = %body.cause,
    page_version = %LogValue::of(body.page_version.as_deref()),
    peer_version = %LogValue::of(body.peer_version.as_deref()),
    script_path = %LogValue::of(body.script_path.as_deref()),
    client_ts = %body.client_ts,
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}
