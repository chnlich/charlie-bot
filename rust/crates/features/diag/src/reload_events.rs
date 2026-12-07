//! The reload-line client events: the page-load fields that identify a navigation and the
//! `version_mismatch` event a page posts when it stays in place.

use charliebot_compat::request_body::{
  BodyModel, CLIENT_TS, Field, FieldType, integer_field, optional_text_field_ref, text_field,
};
use charliebot_compat::validation::Bound;
use serde_json::Value;

use crate::client_event_common::{LogValue, MAX_TIMESTAMP_CHARS};
use crate::context_fields::{CLIENT_EVENT_LOG_MESSAGE, PAGE_VERSION_FIELD, TAB_ID_FIELD};
use crate::resource_timing_fields::{
  REQUEST_START_MS_FIELD, RESPONSE_END_MS_FIELD, RESPONSE_START_MS_FIELD, TRANSFER_SIZE_FIELD,
};

/// The largest URL one page load's resource timing row carries.
const MAX_RESOURCE_URL_CHARS: usize = 2048;

/// The largest tab id, asset version or feature path one reload event carries.
const MAX_TAB_ID_CHARS: usize = 128;
const MAX_VERSION_CHARS: usize = 256;
const MAX_SCRIPT_PATH_CHARS: usize = 1024;

pub(crate) const PAGE_LOAD_CAUSES: &[&str] =
  &["open", "bootstrap_failure", "stale_asset", "feature_version", "protocol_reload", "user_update", "bfcache_version"];
pub(crate) const VERSION_MISMATCH_CAUSES: &[&str] = &["stale_asset", "feature_version"];
const NAVIGATION_TYPES: &[&str] = &["navigate", "reload", "back_forward"];
const OPEN_CASES: &[&str] = &["A", "B", "C"];
const CONTENT_SOURCES: &[&str] = &["network", "stored"];
const MAX_PAGE_LOAD_RESOURCES: usize = 16;

/// One render-blocking file the page loaded from another origin: its Resource Timing in ms from
/// navigation start, and its body bytes. A null field is an entry the browser did not report.
const RENDER_BLOCKING_FIELDS: &[Field] = &[
  Field::required("url", FieldType::String).max_length(MAX_RESOURCE_URL_CHARS),
  Field::required("start_ms", FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required(RESPONSE_END_MS_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required(TRANSFER_SIZE_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("encoded_body_size", FieldType::NullableInteger).ge(Bound::Int(0)),
];
const RENDER_BLOCKING_BODY: BodyModel = BodyModel::required(RENDER_BLOCKING_FIELDS).forbid_extra();

/// One same-origin resource timing of the page load: the document or a same-origin render-blocking
/// file. The link estimate reads its round trip and throughput.
const SAME_ORIGIN_FIELDS: &[Field] = &[
  Field::required("url", FieldType::String).max_length(MAX_RESOURCE_URL_CHARS),
  Field::required(REQUEST_START_MS_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required(RESPONSE_START_MS_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required(RESPONSE_END_MS_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("encoded_body_size", FieldType::NullableInteger).ge(Bound::Int(0)),
];
const SAME_ORIGIN_BODY: BodyModel = BodyModel::required(SAME_ORIGIN_FIELDS).forbid_extra();

/// The page-load body holds the document's Navigation Timing, once per page load. It carries the
/// cause the navigating path announced, the open case, and the timings of the first chat render
/// and the first catch-up. Beside those sit the page's render-blocking and same-origin resource
/// timings. The open case and the content source are null on a page without a session.
const PAGE_LOAD_FIELDS: &[Field] = &[
  Field::required("kind", FieldType::Literal(&["page_load"])),
  Field::required(RESPONSE_END_MS_FIELD, FieldType::Integer).ge(Bound::Int(0)),
  Field::required("dom_content_loaded_ms", FieldType::Integer).ge(Bound::Int(0)),
  Field::optional(TRANSFER_SIZE_FIELD, FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("cause", FieldType::Literal(PAGE_LOAD_CAUSES)),
  Field::required("navigation_type", FieldType::NullableLiteral(NAVIGATION_TYPES)),
  Field::required("was_discarded", FieldType::NullableBoolean),
  Field::required(TAB_ID_FIELD, FieldType::String).max_length(MAX_TAB_ID_CHARS),
  Field::required(PAGE_VERSION_FIELD, FieldType::NullableString).max_length(MAX_VERSION_CHARS),
  Field::required("peer_version", FieldType::NullableString).max_length(MAX_VERSION_CHARS),
  Field::required("script_path", FieldType::NullableString).max_length(MAX_SCRIPT_PATH_CHARS),
  Field::required("newest_message_ms", FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("current_ms", FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("return_ms", FieldType::NullableInteger).ge(Bound::Int(0)),
  Field::required("open_case", FieldType::NullableLiteral(OPEN_CASES)),
  Field::required("content_source", FieldType::NullableLiteral(CONTENT_SOURCES)),
  Field::required("offline_shell", FieldType::Boolean),
  Field::required("render_blocking", FieldType::ModelList { model: &RENDER_BLOCKING_BODY })
    .max_length(MAX_PAGE_LOAD_RESOURCES),
  Field::required("same_origin", FieldType::ModelList { model: &SAME_ORIGIN_BODY }).max_length(MAX_PAGE_LOAD_RESOURCES),
  Field::required(CLIENT_TS, FieldType::String).max_length(MAX_TIMESTAMP_CHARS),
];
pub(crate) const PAGE_LOAD_BODY: BodyModel = BodyModel::required(PAGE_LOAD_FIELDS).forbid_extra();

/// The version-mismatch body: a mismatch the page handled without navigating.
const VERSION_MISMATCH_FIELDS: &[Field] = &[
  Field::required("kind", FieldType::Literal(&["version_mismatch"])),
  Field::required(TAB_ID_FIELD, FieldType::String).max_length(MAX_TAB_ID_CHARS),
  Field::required("cause", FieldType::Literal(VERSION_MISMATCH_CAUSES)),
  Field::required(PAGE_VERSION_FIELD, FieldType::NullableString).max_length(MAX_VERSION_CHARS),
  Field::required("peer_version", FieldType::NullableString).max_length(MAX_VERSION_CHARS),
  Field::required("script_path", FieldType::NullableString).max_length(MAX_SCRIPT_PATH_CHARS),
  Field::required(CLIENT_TS, FieldType::String).max_length(MAX_TIMESTAMP_CHARS),
];
pub(crate) const VERSION_MISMATCH_BODY: BodyModel = BodyModel::required(VERSION_MISMATCH_FIELDS).forbid_extra();

/// The one `diag_client` line of a page load, its reload context beside the timings the line already carried.
pub(crate) fn log_page_load(values: &serde_json::Map<String, Value>, forwarded_for: &str) {
  tracing::info!(
    kind = "page_load",
    response_end_ms = %integer_field(values, RESPONSE_END_MS_FIELD).expect("a required integer validates to a value"),
    dom_content_loaded_ms = %integer_field(values, "dom_content_loaded_ms")
      .expect("a required integer validates to a value"),
    transfer_size = %LogValue::of_int(integer_field(values, TRANSFER_SIZE_FIELD)),
    cause = %text_field(values, "cause"),
    navigation_type = %LogValue::of(optional_text_field_ref(values, "navigation_type")),
    was_discarded = %values.get("was_discarded").expect("a required boolean validates to a value"),
    tab_id = %text_field(values, TAB_ID_FIELD),
    page_version = %LogValue::of(optional_text_field_ref(values, PAGE_VERSION_FIELD)),
    peer_version = %LogValue::of(optional_text_field_ref(values, "peer_version")),
    script_path = %LogValue::of(optional_text_field_ref(values, "script_path")),
    newest_message_ms = %LogValue::of_int(integer_field(values, "newest_message_ms")),
    current_ms = %LogValue::of_int(integer_field(values, "current_ms")),
    return_ms = %LogValue::of_int(integer_field(values, "return_ms")),
    open_case = %LogValue::of(optional_text_field_ref(values, "open_case")),
    content_source = %LogValue::of(optional_text_field_ref(values, "content_source")),
    offline_shell = %values.get("offline_shell").expect("a required boolean validates to a value"),
    render_blocking = %values.get("render_blocking").expect("a required list validates to a value"),
    same_origin = %values.get("same_origin").expect("a required list validates to a value"),
    client_ts = %text_field(values, CLIENT_TS),
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}

/// The one `diag_client` line of a mismatch that stayed in place.
pub(crate) fn log_version_mismatch(values: &serde_json::Map<String, Value>, forwarded_for: &str) {
  tracing::info!(
    kind = "version_mismatch",
    tab_id = %text_field(values, TAB_ID_FIELD),
    cause = %text_field(values, "cause"),
    page_version = %LogValue::of(optional_text_field_ref(values, PAGE_VERSION_FIELD)),
    peer_version = %LogValue::of(optional_text_field_ref(values, "peer_version")),
    script_path = %LogValue::of(optional_text_field_ref(values, "script_path")),
    client_ts = %text_field(values, CLIENT_TS),
    forwarded_for = %forwarded_for,
    message = CLIENT_EVENT_LOG_MESSAGE
  );
}
