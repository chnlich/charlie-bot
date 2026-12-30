//! Per-session read routes used by the chat view.

use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use charliebot_agents::pool_display::session_detail_shown;
use charliebot_agents::usage::SessionUsage;
use charliebot_cli_common::fields::LIMIT;
#[cfg(test)]
use charliebot_compat::compression::gzip_level_one;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, coded_entity_tag, coded_response, json_bytes_response,
};
use charliebot_compat::kept_form::CachedEncoding;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::routing::get_only;
use charliebot_compat::{responses, static_files};
use charliebot_core::event_types;
use charliebot_core::paging;
use charliebot_core::text_repr;
use charliebot_core::timefmt::duration_millis;
use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_services::task_errors::task_http_error;
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_FIELD, SOURCE_SESSION_ID_FIELD};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::projection::PENDING_DRAFT_FIELD;
use charliebot_store::run_records::{HostBoot, RunFacts, RunOrder, RunRecord};
use charliebot_store::{Store, StoreError, StoreResult, TaskFacts, path_error};
use http::header::HeaderValue;
use serde_json::{Map, Value, json};

use crate::SessionRouteState;
use crate::api;
use crate::listener_overlay;
use crate::page_phases::PagePhases;
use crate::route_support::{Query, blocking_store};
use crate::{listing, worker_transcript};

mod bootstrap_body_memo;
mod bootstrap_payload;
mod events_file;
mod events_from_user;
mod events_range;
mod events_read;
mod live_state;
#[cfg(test)]
mod live_state_tests;
mod negotiation;
mod operator_names;
mod page_bootstrap;

use bootstrap_body_memo::cached_bootstrap_body;
pub(crate) use bootstrap_payload::response_metadata;
pub use bootstrap_payload::{
  ACTIVE_BACKEND_FIELD, ACTIVE_BACKEND_TYPE_FIELD, BootstrapPayload, NEW_SINCE_SEEN_COUNT_FIELD,
  OLDER_FOR_YOU_FIELD, build_bootstrap_payload,
};
#[cfg(test)]
use bootstrap_payload::{
  BOOTSTRAP_MESSAGE_LIMIT, FIRST_SCREEN_WIRE_BUDGET_BYTES, NewestTurn, PLAN_REGISTRY_FIELD,
  PLAN_REGISTRY_WIRE_CAP_BYTES, displayed_backend_id, fit_first_screen_payload,
  next_bootstrap_read, worker_turn_start_after,
};
use bootstrap_payload::{EventLogIdentity, active_backend_payload, live_event_log_identity};
use events_range::events_range_messages;
use events_read::store_error;
pub use live_state::{LiveState, live_state, live_state_timed};
pub use page_bootstrap::{PageBootstrap, PageBootstrapMemo, page_bootstrap_timed};

/// The response header carrying the wire bytes the payload would take without the trim: the size a
/// realistic switch target's content has to reach. The header also states what the trim saved on
/// this answer.
pub const BOOTSTRAP_UNTRIMMED_BYTES_HEADER: &str = "x-bootstrap-untrimmed-bytes";
/// The most lines one events window may ask for.
const EVENTS_WINDOW_MAX_LINES: usize = 2_000;
/// The bytes one backwards read of an events window examines at a time.
const EVENTS_WINDOW_CHUNK: u64 = 64 * 1024;
/// The largest page the events route serves. Ordinary paging asks for 40; the "new since your last
/// visit" seek asks for the gap it must cover, capped here so one request stays a bounded read. A
/// worker transcript pages in message ordinals, where the same bound counts messages.
const EVENTS_PAGE_MAX_LIMIT: i64 = 16_384;

/// The session detail, transcript, usage, events, and task-read routes.
pub(crate) fn routes() -> Router<SessionRouteState> {
  Router::new()
    .route(api::SESSION_PENDING_TRIGGERS_PATH, get_only(pending_triggers))
    .route(api::SESSION_BOOTSTRAP_PATH, get_only(session_bootstrap))
    .route(api::SESSION_USAGE_PATH, get_only(session_usage))
    .route(api::SESSION_EVENTS_PATH, get_only(session_events))
    .route(api::SESSION_TRANSCRIPT_PATH, get_only(session_transcript))
    .route(api::SESSION_EVENTS_JSONL_PATH, get_only(events_jsonl))
    .route(api::SESSION_RUNS_PATH, get_only(session_runs))
    .route(api::SESSION_TASK_INPUTS_PENDING_PATH, get_only(pending_task_inputs))
}

pub(crate) async fn session_detail(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  let store = Arc::clone(&features.store);
  let hooks = Arc::clone(&features.hooks);
  match blocking_store(move || session_detail_with_listener(&store, &hooks, &meta.id)).await {
    Ok(payload) => responses::fast_json(StatusCode::OK, &payload),
    Err(error) => task_http_error(error),
  }
}

/// The session detail that the detail route answers with, carrying the `listener` overlay of the place it listens to.
fn session_detail_with_listener(
  store: &Store,
  hooks: &RuntimeHooks,
  session_id: &str,
) -> StoreResult<Value> {
  let mut detail = session_detail_shown(store, session_id)?;
  let object = detail.as_object_mut().expect("a session detail is an object");
  listener_overlay::insert_session_listeners(
    object,
    hooks,
    &store.config().charliebot_home,
    session_id,
  )?;
  Ok(detail)
}

/// `GET /api/sessions/{session_id}/pending-triggers`: the session's pending delayed triggers, `fire_at` ascending.
/// Fired and cancelled records stay out: the transcript shows fired triggers, and the cancel route owns removal.
async fn pending_triggers(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  if let Err(error) = features.store.require_session(&session_id).await {
    return store_error(error);
  }
  let manager = Arc::clone(&handles.0.triggers);
  let triggers = match manager.list_unended_triggers(&session_id).await {
    Ok(triggers) => triggers,
    Err(error) => return responses::internal_error("RuntimeError", format!("{error:#}")),
  };
  let values = match live_state::pending_triggers_value(live_state::pending_sorted(triggers)) {
    Ok(values) => values,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  responses::json(StatusCode::OK, &values)
}

async fn session_bootstrap(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let store = Arc::clone(&features.store);
  let hooks = Arc::clone(&features.hooks);
  let usage_owner = Arc::clone(&handles.0.usage);
  let encoding = ResponseEncoding::for_request(request.headers());
  let submitted = Instant::now();
  let joined = tokio::task::spawn_blocking(move || {
    let blocking_started = Instant::now();
    let mut phases = PagePhases {
      spawn_queue_ms: Some(duration_millis(blocking_started.duration_since(submitted))),
      ..Default::default()
    };
    let live = live_state_timed(&usage_owner, &features, &meta, &mut phases);
    let result = live.and_then(|live| {
      cached_bootstrap_body(&store, &hooks, &cfg, &meta, encoding, &live, Some(&mut phases))
    });
    if let Err(error) = &result {
      phases.error = Some(error.kind().to_string());
    }
    phases.total_blocking_ms = Some(duration_millis(blocking_started.elapsed()));
    (result, phases, Instant::now())
  })
  .await;
  let (result, mut phases, blocking_ended) = match joined {
    Ok(inner) => inner,
    Err(error) => {
      emit_bootstrap_phases(
        &session_id,
        &PagePhases { error: Some(error.to_string()), ..Default::default() },
      );
      return store_error(StoreError::new(error.to_string()));
    }
  };
  phases.blocking_return_ms = Some(duration_millis(blocking_ended.elapsed()));
  emit_bootstrap_phases(&session_id, &phases);
  match result {
    Ok((body, coding, untrimmed, tag)) => bootstrap_response(body, coding, &tag, untrimmed),
    Err(error) => store_error(error),
  }
}

/// `GET /api/sessions/{session_id}/usage`.
async fn session_usage(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  let usage_owner = Arc::clone(&handles.0.usage);
  // Every read is synchronous, and the first one after a release can scan a session's whole history.
  let result =
    blocking_store(move || session_usage_response(&features, &usage_owner, &session_id)).await;
  result.unwrap_or_else(store_error)
}

fn session_usage_response(
  features: &FeatureContext,
  usage_owner: &SessionUsage,
  session_id: &str,
) -> StoreResult<Response> {
  let meta = features.store.require_session_sync(session_id)?;
  let (usage, active_run_id) = live_state::session_usage(usage_owner, &features.store, &meta)?;
  // Read again: the fold can take seconds while the page stays usable, and the page applies this
  // answer's backend and ratings as the current ones.
  let meta = features.store.require_session_sync(session_id)?;
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return Ok(responses::internal_error("RuntimeError", error.to_string())),
  };
  let mut payload = Map::new();
  payload.insert("session".to_string(), listed_session_metadata(&features.store, &meta)?);
  payload.insert("usage".to_string(), usage);
  if meta.profile == TaskProfile::Worker {
    payload.insert("active_run_id".to_string(), active_run_id.map_or(Value::Null, Value::String));
  }
  let mut response_meta = meta;
  response_meta.run_backend = listing::run_backend(&features.store, &response_meta)?;
  response_meta.thinking_since = features.store.busy_since(session_id);
  payload.extend(active_backend_payload(&features.store, &response_meta, &cfg)?);
  Ok(responses::fast_json(StatusCode::OK, &Value::Object(payload)))
}

/// The events pages this route keeps, each the body it built while its inputs still held their value.
///
/// A page is fixed by the lines it covers. A page far inside a long log covers lines no append touches, so the
/// same request answers the same bytes until the log is rewritten. Building it parses and projects the page's events
/// on every request. A reader who scrolls back and forth asks for the same pages again, so the memo serves the
/// body it already built. A body past [`EVENTS_PAGE_MEMO_MAX_BODY_BYTES`] is not kept.
#[derive(Default)]
struct EventsPageMemo {
  entries: Mutex<Vec<(EventsPageKey, Bytes)>>,
}

/// The pages one server keeps: a reader's last few pages, which its scrolling moves between.
const EVENTS_PAGE_MEMO_ENTRIES: usize = 4;

/// The longest body the memo keeps. A page whose messages run large can pass it at any limit, and such a page builds
/// on every request rather than holding megabytes of body per entry.
const EVENTS_PAGE_MEMO_MAX_BODY_BYTES: usize = 1024 * 1024;

/// The inputs an events page body reads are the session, the page's range in the absolute event index, and the
/// archive split that index counts. The key also holds the identity of the live log the range ends in.
///
/// An appended event moves the log's identity, so a page the new event can reach builds again. An archive write moves
/// the offset, which names which events the range covers.
struct EventsPageKey {
  session_id: String,
  before: i64,
  limit: usize,
  archive_offset: usize,
  events: EventLogIdentity,
}

impl EventsPageKey {
  /// Whether this key's inputs still hold these values.
  fn matches(&self, inputs: &EventsPageInputs<'_>) -> bool {
    self.session_id == inputs.session_id
      && self.before == inputs.before
      && self.limit == inputs.limit
      && self.archive_offset == inputs.archive_offset
      && self.events == inputs.events
  }
}

/// One request's page inputs, borrowed from the values the request read, so a memo hit compares them without building
/// the key it already holds.
struct EventsPageInputs<'a> {
  session_id: &'a str,
  before: i64,
  limit: usize,
  archive_offset: usize,
  events: EventLogIdentity,
}

static EVENTS_PAGE_MEMO: LazyLock<EventsPageMemo> = LazyLock::new(EventsPageMemo::default);

impl EventsPageMemo {
  /// The body this memo built for the request's inputs, moved to the newest slot.
  fn served(&self, inputs: &EventsPageInputs<'_>) -> Option<Bytes> {
    let mut entries = self.entries.lock().expect("the events page memo mutex is not poisoned");
    let at = entries.iter().position(|(key, _)| key.matches(inputs))?;
    let entry = entries.remove(at);
    let body = entry.1.clone();
    entries.push(entry);
    Some(body)
  }

  /// Keeps `body` for the request's inputs, evicting the page served longest ago.
  fn keep(&self, inputs: &EventsPageInputs<'_>, body: Bytes) {
    if body.len() > EVENTS_PAGE_MEMO_MAX_BODY_BYTES {
      return;
    }
    let key = EventsPageKey {
      session_id: inputs.session_id.to_string(),
      before: inputs.before,
      limit: inputs.limit,
      archive_offset: inputs.archive_offset,
      events: inputs.events,
    };
    let mut entries = self.entries.lock().expect("the events page memo mutex is not poisoned");
    entries.push((key, body));
    while entries.len() > EVENTS_PAGE_MEMO_ENTRIES {
      entries.remove(0);
    }
  }
}

async fn session_events(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  let query = Query::new(&request);
  let before = match query.parse_int("before", None, None, None) {
    Ok(before) => before,
    Err(response) => return *response,
  };
  let raw_limit = match query.parse_int(LIMIT, Some(40), None, None) {
    Ok(limit) => limit,
    Err(response) => return *response,
  };
  let limit = raw_limit.clamp(1, EVENTS_PAGE_MAX_LIMIT) as usize;
  let archive_offset =
    usize::try_from(meta.archive_offset.max(0)).expect("non-negative archive offset fits usize");
  let from_user = match events_from_user::requested(&query) {
    Ok(from_user) => from_user,
    Err(response) => return *response,
  };
  if from_user {
    let worker = meta.profile == TaskProfile::Worker;
    return events_from_user::answer(features, session_id, worker, before, limit).await;
  }

  if meta.profile == TaskProfile::Worker {
    let transcript = match worker_transcript::load_worker_transcript(&features.store, &session_id) {
      Ok(transcript) => transcript,
      Err(error) => return store_error(error),
    };
    let (messages, next_before, has_more) =
      transcript.projection.slice_before(to_index(before), limit);
    let mut page = json!({
      "messages": messages,
      (api::HAS_MORE_FIELD): has_more,
      (api::NEXT_BEFORE_FIELD): next_before,
    });
    if let Err(error) = features.store.insert_pickups(&session_id, &mut page, &["messages"]) {
      return store_error(error);
    }
    return responses::fast_json(StatusCode::OK, &page);
  }

  // A session reads its page from the live log, whose identity names the lines behind the answer. A session whose log
  // is gone builds its page every time, because no identity would keep the memo honest.
  let events = match live_event_log_identity(&features.store, &session_id) {
    Ok(Some(events)) => events,
    Ok(None) => {
      return events_page_response(&features, &session_id, archive_offset, before, limit, None);
    }
    Err(error) => return store_error(error),
  };
  let inputs = EventsPageInputs { session_id: &session_id, before, limit, archive_offset, events };
  if let Some(body) = EVENTS_PAGE_MEMO.served(&inputs) {
    return responses::fast_json_shared(StatusCode::OK, body);
  }
  events_page_response(&features, &session_id, archive_offset, before, limit, Some(inputs))
}

/// The page's response, kept in the memo under `inputs` when the page has an identity to keep it under.
fn events_page_response(
  features: &Arc<FeatureContext>,
  session_id: &str,
  archive_offset: usize,
  before: i64,
  limit: usize,
  inputs: Option<EventsPageInputs<'_>>,
) -> Response {
  let payload = match events_range_page(&features.store, session_id, archive_offset, before, limit)
  {
    Ok(payload) => payload,
    Err(error) => return store_error(error),
  };
  let body = Bytes::from(charliebot_compat::json::fast_json_bytes(&payload));
  if let Some(inputs) = inputs {
    EVENTS_PAGE_MEMO.keep(&inputs, body.clone());
  }
  responses::fast_json_shared(StatusCode::OK, body)
}

/// The messages of the page that ends at or before `before`, an absolute event index whose space counts the archived
/// events before the live ones.
///
/// A `before` past the history's end names the newest page, so a caller that does not know the history's length still
/// reads the newest message.
fn events_range_page(
  store: &Store,
  session_id: &str,
  archive_offset: usize,
  before: i64,
  limit: usize,
) -> StoreResult<Value> {
  let (_, live_events, _) = store.load_chat_events_tail(session_id, 0)?;
  let before = usize::try_from(before.max(0)).unwrap_or(usize::MAX);
  let (messages, start, has_more) =
    events_range_messages(store, session_id, archive_offset, live_events, before, limit)?;
  let mut page = json!({
    "messages": messages,
    (api::HAS_MORE_FIELD): has_more,
    (api::NEXT_BEFORE_FIELD): start,
  });
  store.insert_mention_names(session_id, &mut page, &["messages"])?;
  store.insert_pickups(session_id, &mut page, &["messages"])?;
  Ok(page)
}

async fn session_transcript(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let query = Query::new(&request);
  let after = match query.parse_int("after", Some(0), Some(0), None) {
    Ok(after) => after,
    Err(response) => return *response,
  };
  let revision = query.get("revision").unwrap_or("");
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  if meta.profile != TaskProfile::Worker {
    return responses::json(
      StatusCode::BAD_REQUEST,
      &json!({"detail": format!("session {session_id} has no worker transcript")}),
    );
  }
  let transcript = match worker_transcript::load_worker_transcript(&features.store, &session_id) {
    Ok(transcript) => transcript,
    Err(error) => return store_error(error),
  };
  let reset = revision.is_empty() || revision != transcript.revision;
  let committed = transcript.projection.committed();
  let messages = if reset { committed } else { committed.get(to_index(after)..).unwrap_or(&[]) };
  let thinking_since =
    features.store.busy_since(&session_id).map_or(Value::Null, |at| json!(at.to_isoformat_text()));
  let body = transcript_json_body(TranscriptJson {
    messages,
    total: committed.len(),
    pending_draft: transcript.projection.pending_draft(),
    revision: &transcript.revision,
    reset,
    active_run_id: transcript.active_run_id.as_deref(),
    summary: &transcript.summary,
    thinking_since: &thinking_since,
  });
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(header::CONTENT_LENGTH, body.len())
    .body(Body::from(body))
    .expect("worker transcript response builds")
}

// Borrow the cached projection through serialization.
struct TranscriptJson<'a> {
  messages: &'a [Arc<Value>],
  total: usize,
  pending_draft: Option<&'a Value>,
  revision: &'a str,
  reset: bool,
  active_run_id: Option<&'a str>,
  summary: &'a Value,
  thinking_since: &'a Value,
}

fn transcript_json_body(transcript: TranscriptJson<'_>) -> Vec<u8> {
  let mut body = Vec::new();
  body.extend_from_slice(b"{\"messages\":[");
  let indexed_messages = transcript.messages.iter().enumerate();
  for (index, message) in indexed_messages {
    if index > 0 {
      body.push(b',');
    }
    body.extend_from_slice(&charliebot_compat::json::fast_json_bytes(message.as_ref()));
  }
  body.extend_from_slice(b"],\"total\":");
  append_fast_json(&mut body, &json!(transcript.total));
  body.extend_from_slice(b",\"");
  body.extend_from_slice(PENDING_DRAFT_FIELD.as_bytes());
  body.extend_from_slice(b"\":");
  if let Some(pending_draft) = transcript.pending_draft {
    append_fast_json(&mut body, pending_draft);
  } else {
    body.extend_from_slice(b"null");
  }
  body.extend_from_slice(b",\"revision\":");
  append_fast_json(&mut body, &json!(transcript.revision));
  body.extend_from_slice(b",\"reset\":");
  append_fast_json(&mut body, &json!(transcript.reset));
  body.extend_from_slice(b",\"active_run_id\":");
  append_fast_json(&mut body, &json!(transcript.active_run_id));
  body.extend_from_slice(b",\"summary\":");
  append_fast_json(&mut body, transcript.summary);
  body.extend_from_slice(b",\"thinking_since\":");
  append_fast_json(&mut body, transcript.thinking_since);
  body.push(b'}');
  body
}

fn append_fast_json(body: &mut Vec<u8>, value: &Value) {
  body.extend_from_slice(&charliebot_compat::json::fast_json_bytes(value));
}

async fn events_jsonl(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let path = features.store.chat_events_path(&session_id);
  // The file opens once. Its fstat names the size and tag of every answer, and each answer reads its bytes through
  // this handle, so an append after the fstat reaches neither the bytes nor the tag.
  let opened = File::open(&path).and_then(|file| file.metadata().map(|metadata| (file, metadata)));
  let (file, metadata) = match opened {
    Ok((file, metadata)) if metadata.is_file() => (file, metadata),
    Ok(_) => return events_file_not_found(),
    Err(error) if error.kind() == ErrorKind::NotFound => return events_file_not_found(),
    Err(error) => {
      return responses::internal_error("OSError", format!("{}: {error}", path.display()));
    }
  };
  let query = Query::new(&request);
  let tail = match query.get("tail") {
    Some(_) => match query.parse_int("tail", None, Some(1), Some(EVENTS_WINDOW_MAX_LINES as i64)) {
      Ok(tail) => Some(tail as usize),
      Err(response) => return *response,
    },
    None => None,
  };
  let before = match query.get("before") {
    Some(_) if tail.is_none() => {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": "before requires tail"}),
      );
    }
    Some(_) => match query.parse_int("before", None, Some(0), None) {
      Ok(before) => Some(before as u64),
      Err(response) => return *response,
    },
    None => None,
  };
  let encoding = ResponseEncoding::for_request(request.headers());
  if let Some(tail) = tail {
    let size = metadata.size();
    // A window takes brotli for a client that accepts it, else gzip, else identity (`for_window_request`). The coded
    // form is kept per file version and request, so a repeat request reads the kept bytes. The full file below keeps
    // `encoding`.
    let window_coding = ResponseEncoding::for_window_request(request.headers()).compressed();
    let result = tokio::task::spawn_blocking(move || {
      let (body, start) = events_window(&path, size, tail, before)?;
      let compressed = window_coding.map(|coding| CachedEncoding {
        encoding: coding,
        bytes: negotiation::window_form(&path, &metadata, tail, before, coding, &body),
      });
      Ok::<_, StoreError>((body, compressed, start))
    })
    .await;
    return match result {
      Ok(Ok((body, compressed, start))) => {
        negotiation::events_window_response(body, compressed, start)
      }
      Ok(Err(error)) => store_error(error),
      Err(error) => store_error(StoreError::new(error.to_string())),
    };
  }
  let Some(coding) = encoding.compressed() else {
    return events_file::serve_identity(path, file, metadata, request.headers().clone()).await;
  };
  let identity_tag = static_files::file_identity_etag(&metadata, false);
  let headers = request.headers().clone();
  let result = tokio::task::spawn_blocking(move || {
    // A `.br` sibling is the precompressed brotli answer, so it serves in place of the per-request form.
    if coding == CompressedEncoding::Brotli && events_file::brotli_sibling(&path)?.is_some() {
      return events_file::identity_answer(&path, file, metadata, &headers);
    }
    let body = negotiation::compress_file(&path, &file, &metadata, coding)?;
    Ok(negotiation::events_compressed_response(body, coding, &identity_tag))
  })
  .await;
  match result {
    Ok(Ok(response)) => response,
    Ok(Err(error)) => store_error(error),
    Err(error) => store_error(StoreError::new(error.to_string())),
  }
}

/// The last `tail` lines of the events file that end at or before byte `before` (the file end when `before` is
/// `None`). The tuple also names the byte offset where the window starts.
///
/// A `before` that lands inside a line snaps down to the previous line boundary, so every returned byte belongs to
/// whole lines. The scan reads backwards from the end of the window and stops once `tail` line breaks lie behind it.
/// A window of a few hundred lines therefore costs a few reads instead of a read of the whole file.
fn events_window(
  path: &Path,
  size: u64,
  tail: usize,
  before: Option<u64>,
) -> StoreResult<(Bytes, u64)> {
  let mut file = File::open(path).map_err(|error| path_error(path, error))?;
  let mut end = before.map_or(size, |offset| offset.min(size));
  if end > 0 && end < size && read_at(&mut file, end - 1, 1)?[0] != b'\n' {
    end = line_boundary(&mut file, end)?;
  }
  // The file's final line counts as a line even when it carries no terminator.
  let mut lines =
    usize::from(end == size && end > 0 && read_at(&mut file, end - 1, 1)?[0] != b'\n');
  let mut cursor = end;
  loop {
    let from = cursor.saturating_sub(EVENTS_WINDOW_CHUNK);
    let chunk = read_at(&mut file, from, cursor - from)?;
    let backward_indexes = (0..chunk.len()).rev();
    for index in backward_indexes {
      if chunk[index] == b'\n' {
        lines += 1;
        if lines > tail {
          let start = from + index as u64 + 1;
          return Ok((Bytes::from(read_at(&mut file, start, end - start)?), start));
        }
      }
    }
    cursor = from;
    if cursor == 0 {
      return Ok((Bytes::from(read_at(&mut file, 0, end)?), 0));
    }
  }
}

/// The largest line boundary at or before `offset`: 0, or the byte after the last newline before it.
fn line_boundary(file: &mut File, offset: u64) -> StoreResult<u64> {
  let mut cursor = offset;
  while cursor > 0 {
    let from = cursor.saturating_sub(EVENTS_WINDOW_CHUNK);
    let chunk = read_at(file, from, cursor - from)?;
    if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
      return Ok(from + index as u64 + 1);
    }
    cursor = from;
  }
  Ok(0)
}

/// `length` bytes of the file from `start`.
fn read_at(file: &mut File, start: u64, length: u64) -> StoreResult<Vec<u8>> {
  let length = usize::try_from(length)
    .map_err(|_| StoreError::new(format!("events window of {length} bytes is too large")))?;
  let mut buffer = vec![0u8; length];
  file.seek(SeekFrom::Start(start)).map_err(|error| StoreError::new(error.to_string()))?;
  file.read_exact(&mut buffer).map_err(|error| StoreError::new(error.to_string()))?;
  Ok(buffer)
}

/// The reason a run waits in the held queue, or none for a run that is not held. The reason says why the run waits and
/// how many held runs are ahead of it, so a run that the list does not name carries no such field.
fn held_reason_of<'a>(
  held: &'a [HeldRunReason],
  session_id: &str,
  run_id: &str,
) -> Option<&'a str> {
  held
    .iter()
    .find(|held_run| held_run.session_id == session_id && held_run.run_id == run_id)
    .map(|held_run| held_run.held_reason.as_str())
}

async fn session_runs(
  State(SessionRouteState(handles)): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
  request: Request<Body>,
) -> Response {
  let features = &handles.features;
  let query = Query::new(&request);
  let limit = match query.parse_int(LIMIT, Some(100), Some(1), Some(500)) {
    Ok(limit) => limit as usize,
    Err(response) => return *response,
  };
  let cursor = query.get("cursor");
  let order = query.get("order").unwrap_or("asc");
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  let run_order = match order {
    "asc" => RunOrder::Ascending,
    "desc" => RunOrder::Descending,
    other => {
      return responses::json(
        StatusCode::BAD_REQUEST,
        &json!({"detail": format!("unknown runs order: {} (use 'asc' or 'desc')", text_repr::str_repr(other))}),
      );
    }
  };
  let page = match features.store.list_runs_page_sync(&meta.id, cursor, limit, run_order) {
    Ok(page) => page,
    Err(error) if is_bad_run_cursor(&error) => {
      return responses::json(StatusCode::BAD_REQUEST, &json!({"detail": error.to_string()}));
    }
    Err(error) => return store_error(error),
  };
  let node = match features.store.node_state(&meta.id) {
    Ok(node) => node,
    Err(error) => return store_error(error),
  };
  let held = match handles.tasks.adapter.held_run_reasons() {
    Ok(held) => held,
    Err(error) => return store_error(error),
  };
  let mut boot = HostBoot::default();
  let mut items = Vec::with_capacity(page.items.len());
  for run in page.items {
    let state = match node.display_state(&run, &mut boot) {
      Ok(state) => state.as_str(),
      Err(error) => return store_error(error),
    };
    let mut row = match serde_json::to_value(&run) {
      Ok(row) => row,
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    };
    let object = row.as_object_mut().expect("run record serializes to an object");
    object.insert("state".to_string(), Value::String(state.to_string()));
    object.insert(
      event_types::STOP_REQUESTED.to_string(),
      Value::Bool(node.runs.stop_requested(&run.id, None)),
    );
    if let Some(reason) = held_reason_of(&held, &meta.id, &run.id) {
      object.insert("held_reason".to_string(), Value::String(reason.to_string()));
    }
    items.push(row);
  }
  responses::fast_json(
    StatusCode::OK,
    &json!({"items": items, (paging::NEXT_CURSOR): page.next_cursor}),
  )
}

async fn pending_task_inputs(
  State(features): State<Arc<FeatureContext>>,
  AxumPath(session_id): AxumPath<String>,
) -> Response {
  let meta = match features.store.require_session(&session_id).await {
    Ok(meta) => meta,
    Err(error) => return store_error(error),
  };
  let node_facts = match features.store.node_facts(&meta.id) {
    Ok(facts) => facts,
    Err(error) => return task_http_error(error),
  };
  let facts = match node_facts.task() {
    Ok(facts) => facts,
    Err(error) => return task_http_error(error),
  };
  let run_records = match features.store.list_run_records_sync(&meta.id) {
    Ok(runs) => runs,
    Err(error) => return task_http_error(error),
  };
  let run_facts = match features.store.run_facts(&meta.id) {
    Ok(facts) => facts,
    Err(error) => return task_http_error(error),
  };
  let pending = match pending_input_events(facts, &run_records, &run_facts, &meta.id) {
    Ok(pending) => pending,
    Err(error) => return task_http_error(error),
  };
  let items = match pending.iter().map(pending_input_value).collect::<StoreResult<Vec<Value>>>() {
    Ok(items) => items,
    Err(error) => return store_error(error),
  };
  responses::fast_json(StatusCode::OK, &json!({"items": items}))
}

fn pending_input_events(
  facts: &TaskFacts,
  runs: &[RunRecord],
  run_facts: &RunFacts,
  session_id: &str,
) -> StoreResult<Vec<Value>> {
  if facts.boundary_index.is_none() && facts.imported_pending_ids.is_empty() {
    return Err(charliebot_store::task_node_absence::not_a_task_tree_node(session_id));
  }
  let mut claimed = HashSet::new();
  for run in runs {
    let launched = run.pid.is_some() || run_facts.terminal_outcome(&run.id)?.is_some();
    if !launched && run_facts.stop_requested(&run.id, None) {
      continue;
    }
    claimed.extend(run.input_event_ids.iter().cloned());
  }
  let mut seen = HashSet::new();
  Ok(
    facts
      .input_candidates
      .iter()
      .map(|event| event.to_value())
      .filter(|event| {
        let input_id = text_repr::field_text(event.get("id"));
        !facts.confirmed_input_ids.contains(&input_id)
          && !claimed.contains(&input_id)
          && seen.insert(input_id)
      })
      .collect(),
  )
}

fn pending_input_value(event: &Value) -> StoreResult<Value> {
  let timestamp = match event.get("timestamp") {
    None | Some(Value::Null) => Value::Null,
    Some(Value::String(timestamp)) => {
      let timestamp = UtcDateTime::parse(timestamp)
        .map_err(|error| StoreError::new(format!("invalid pending input timestamp: {error}")))?;
      Value::String(timestamp.to_str())
    }
    Some(value) => {
      return Err(StoreError::new(format!("invalid pending input timestamp: {value}")));
    }
  };
  let text = event
    .get("content")
    .filter(|value| text_repr::is_truthy(*value))
    .or_else(|| event.get("summary").filter(|value| text_repr::is_truthy(*value)))
    .map_or_else(String::new, |value| text_repr::field_text(Some(value)));
  Ok(json!({
    "id": text_repr::field_text(event.get("id")),
    "type": text_repr::field_text(event.get("type")),
    "timestamp": timestamp,
    (ACTOR_FIELD): event.get(ACTOR_FIELD).cloned().unwrap_or(Value::Null),
    (SOURCE_SESSION_ID_FIELD): event.get(SOURCE_SESSION_ID_FIELD).cloned().unwrap_or(Value::Null),
    (event_types::FROM_SESSION_NAME): event.get(event_types::FROM_SESSION_NAME).cloned().unwrap_or(Value::Null),
    (event_types::NO_WAKE): event.get(event_types::NO_WAKE).cloned().unwrap_or(Value::Null),
    "text": text,
  }))
}

fn listed_session_metadata(store: &Store, meta: &SessionMetadata) -> StoreResult<Value> {
  listing::metadata_value(store, &response_metadata(store, meta)?)
}

fn is_bad_run_cursor(error: &StoreError) -> bool {
  let detail = error.to_string();
  detail.starts_with("malformed run page cursor")
    || detail.starts_with("run page cursor was minted")
}

fn events_file_not_found() -> Response {
  responses::json(StatusCode::NOT_FOUND, &json!({"detail": "Events file not found"}))
}

/// The one `bootstrap_phases` event of a finished bootstrap request, success or failure: the spawn, live-state,
/// payload and compression phases as counts, byte lengths, memo states and timings — the fields the chat page's
/// `page_load_phases` event reports, minus the page-only reads.
fn emit_bootstrap_phases(session_id: &str, phases: &PagePhases) {
  tracing::info!(
    session_id,
    spawn_queue_ms = ?phases.spawn_queue_ms,
    blocking_return_ms = ?phases.blocking_return_ms,
    total_blocking_ms = ?phases.total_blocking_ms,
    live_state_ms = ?phases.live_state_ms,
    live_transcript_ms = ?phases.live_transcript_ms,
    live_usage_fold_ms = ?phases.live_usage_fold_ms,
    live_usage_resolver_ms = ?phases.live_usage_resolver_ms,
    live_usage_window_ms = ?phases.live_usage_window_ms,
    live_triggers_ms = ?phases.live_triggers_ms,
    bootstrap_inputs_ms = ?phases.bootstrap_inputs_ms,
    bootstrap_status_lock_wait_ms = ?phases.bootstrap_status_lock_wait_ms,
    bootstrap_memo_wait_ms = ?phases.bootstrap_memo_wait_ms,
    bootstrap_memo_hit = ?phases.bootstrap_memo_hit,
    bootstrap_build_ms = ?phases.bootstrap_build_ms,
    bootstrap_body_ms = ?phases.bootstrap_body_ms,
    bootstrap_bytes = ?phases.bootstrap_bytes,
    compression_ms = ?phases.compression_ms,
    encoding = ?phases.encoding,
    identity_bytes = ?phases.identity_bytes,
    compressed_bytes = ?phases.compressed_bytes,
    error = ?phases.error,
    "bootstrap_phases"
  );
}

/// The bootstrap route's answer: the payload body, plus the header that names the wire bytes the
/// untrimmed payload takes, the size a realistic switch target's content is measured against. A coded body names
/// the identity payload's tag with its coding's name.
fn bootstrap_response(
  body: Bytes,
  coding: Option<CompressedEncoding>,
  identity_tag: &str,
  untrimmed_wire_bytes: usize,
) -> Response {
  let mut response = match coding {
    Some(coding) => {
      coded_response(APPLICATION_JSON, body, coding, &coded_entity_tag(identity_tag, coding))
    }
    None => json_bytes_response(body),
  };
  response.headers_mut().insert(
    BOOTSTRAP_UNTRIMMED_BYTES_HEADER,
    HeaderValue::from_str(&untrimmed_wire_bytes.to_string())
      .expect("a byte count is a valid header value"),
  );
  response
}

fn to_index(value: i64) -> usize {
  usize::try_from(value).unwrap_or(0)
}

#[cfg(test)]
#[path = "detail_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "model_switch_tests.rs"]
mod model_switch_tests;
