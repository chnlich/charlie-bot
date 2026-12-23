//! The chat page, home page and per-session events viewer.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header, request::Parts};
use axum::response::Response;
use bytes::Bytes;
use charliebot_agents::model_pool::{MISSING_BACKEND_OPTION, POOL_MEMBER_FIELD};
use charliebot_agents::pool_display::session_metadata_shown;
use charliebot_cli_common::route;
use charliebot_compat::mimetypes;
use charliebot_compat::mimetypes_table::TEXT_HTML;
use charliebot_compat::responses::{self, Failure};
use charliebot_compat::routing::get_only;
use charliebot_core::config::{CharlieBotConfig, HomeService};
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::paths;
use charliebot_core::timefmt::duration_millis;
use charliebot_services::RuntimeHooks;
use charliebot_services::templating::{STATIC_ASSET_VERSION_KEY, TemplateGlobal, Templating};
use charliebot_session_api::api as session_routes;
use charliebot_session_api::detail::{self, PageBootstrap, PageBootstrapMemo};
use charliebot_session_api::listing::{self, PageRowsMemo};
use charliebot_session_api::page_phases::PagePhases;
use charliebot_store::StoreError;
use charliebot_store::metadata::{NATIVE_MODEL, RUN_BACKEND, SessionMetadata, THINKING_SINCE};
use charliebot_store::projection::{EVENT_COUNT_FIELD, PENDING_DRAFT_FIELD};
use futures_util::future::join_all;
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};

use super::asset_version::stamp_asset_version;
use super::family::Family;
use super::page_load;
use super::page_memos::{
  PAGE_BODY_MEMO_ENTRIES_PER_PAGE, PageCompressed, PageEncoding, encoding_name, page_body,
};

use crate::state::AppState;

pub const FAMILY: Family = Family { routes, matches: |_, path| is_page_path(path) };

fn routes() -> Router<Arc<AppState>> {
  Router::new()
    .route("/", get_only(index))
    .route(crate::auth::OFFLINE_SHELL_WORKER_PATH, get_only(offline_shell_worker))
    .route("/home", get_only(home_page))
    .route("/sessions/{session_id}/events", get_only(events_viewer))
}

fn is_page_path(path: &str) -> bool {
  if path == "/" || path == "/home" {
    return true;
  }
  let Some(rest) = path.strip_prefix("/sessions/") else { return false };
  let Some((session_id, page)) = rest.split_once('/') else { return false };
  !session_id.is_empty() && page == "events"
}

/// Stands in for the chat page's sidebar JSON inside the template.
///
/// The sidebar text is far larger than its template, and the template engine copies every value it writes, so the
/// template writes this placeholder and the finished page substitutes the text once. JSON escapes control characters,
/// so the sidebar text itself never carries this placeholder.
pub(super) const INITIAL_SESSIONS_PLACEHOLDER: &str = "\u{1}charliebot-initial-sessions\u{1}";

/// Stands in for the page's session bootstrap JSON, as [`INITIAL_SESSIONS_PLACEHOLDER`] does for the sidebar text.
///
/// The bootstrap is the page's other large value, and the page writes it as JSON text; the finished page substitutes
/// the text once. JSON escapes control characters, so the bootstrap text never carries this placeholder.
pub(super) const SESSION_BOOTSTRAP_PLACEHOLDER: &str = "\u{2}charliebot-session-bootstrap\u{2}";

/// The text a page without a session bootstrap carries: JSON's `null`.
const NO_SESSION_BOOTSTRAP: &str = "null";

/// The text the shell carries for its sidebar rows: JSON's `null`, which makes the page fetch the listing itself.
const NO_INITIAL_SESSIONS: &str = "null";

/// The chat page's rendered row texts, reused across requests while a row's inputs are unchanged.
static PAGE_ROWS_MEMO: LazyLock<PageRowsMemo> = LazyLock::new(PageRowsMemo::default);

/// The session bootstraps the page built for its last few sessions, each reused while every payload input is
/// unchanged.
static PAGE_BOOTSTRAP_MEMO: LazyLock<PageBootstrapMemo> = LazyLock::new(PageBootstrapMemo::default);

/// The header a navigation preload carries. The offline shell worker reads the preload answer's `X-Asset-Version` to
/// learn the server's build before it serves a stored shell, so the chat page answers a preload with no body and that
/// header.
const NAVIGATION_PRELOAD: &str = "service-worker-navigation-preload";

/// The body-less answer to a navigation preload, naming the server's build, or `None` for any other request.
fn preload_answer(headers: &HeaderMap, templating: &Templating) -> Option<Response> {
  headers.contains_key(NAVIGATION_PRELOAD).then(|| {
    let mut response = Response::builder()
      .status(StatusCode::NO_CONTENT)
      .header(header::CACHE_CONTROL, "no-store")
      .body(Body::empty())
      .expect("a no-content response is valid");
    stamp_asset_version(&mut response, templating);
    response
  })
}

/// The chat page's finished answers, up to [`PAGE_BODY_MEMO_ENTRIES_PER_PAGE`] of them, each kept while every
/// input that shaped it still holds.
///
/// A repeat page request re-checks the session row, its bootstrap and the sidebar text through their own memos,
/// and then pays the page's context again: the session's response value, the backend facts, the context object
/// and the template render. Those read the same values the memo can name, so the route keeps the answer beside
/// the inputs it compared and serves it again. On the 7,160-session mock home the context and the render cost
/// about 65 microseconds of the page's 150-microsecond handler.
#[derive(Default)]
struct IndexAnswerMemo {
  entries: Vec<IndexAnswerEntry>,
}

struct IndexAnswerEntry {
  key: IndexAnswerKey,
  body: Bytes,
  compressed: Option<PageCompressed>,
}

/// Every input that shapes one chat page answer.
///
/// The bootstrap and the sidebar text compare by the shared allocation their own memo keeps, so a repeat request
/// proves them with a pointer. The session row compares by value: the store hands out the cache's own allocation, but
/// an entry that ran past its revalidation window is read again into a new allocation with equal content, and the
/// answer is the same either way. The template globals and the load errors compare by value because the globals carry
/// the config and credentials a reload replaced. The config compares by pointer because a reload builds a new one,
/// and the template revision names the template and static tree. The rest are the small values the request and the
/// page state carry.
#[derive(Clone)]
struct IndexAnswerKey {
  revision: u64,
  encoding: PageEncoding,
  method: String,
  path: String,
  query: String,
  hostname: String,
  auth_enabled: bool,
  session: String,
  meta: Arc<SessionMetadata>,
  bootstrap_text: Arc<String>,
  bootstrap_session: Arc<Value>,
  pending_draft: Value,
  event_count: Value,
  sidebar_text: Arc<String>,
  config: Arc<CharlieBotConfig>,
  globals: Vec<TemplateGlobal>,
  load_errors: Vec<String>,
}

impl IndexAnswerKey {
  /// Whether every input still names the value this key holds.
  fn matches(&self, other: &Self) -> bool {
    self.revision == other.revision
      && self.encoding == other.encoding
      && self.method == other.method
      && self.path == other.path
      && self.query == other.query
      && self.hostname == other.hostname
      && self.auth_enabled == other.auth_enabled
      && self.session == other.session
      && self.meta == other.meta
      && Arc::ptr_eq(&self.bootstrap_text, &other.bootstrap_text)
      && Arc::ptr_eq(&self.bootstrap_session, &other.bootstrap_session)
      && self.pending_draft == other.pending_draft
      && self.event_count == other.event_count
      && Arc::ptr_eq(&self.sidebar_text, &other.sidebar_text)
      && Arc::ptr_eq(&self.config, &other.config)
      && self.globals == other.globals
      && self.load_errors == other.load_errors
  }
}

impl IndexAnswerMemo {
  /// The answer for these inputs, or the one `build` renders and this memo keeps, recording the memo wait, hit and
  /// build lap into `phases`.
  fn answer(
    &mut self,
    key: &IndexAnswerKey,
    build: impl FnOnce(Option<&mut PagePhases>) -> Result<(Bytes, Option<PageCompressed>), Failure>,
    mut phases: Option<&mut PagePhases>,
  ) -> Result<(Bytes, Option<PageCompressed>), Failure> {
    if let Some(at) = self.entries.iter().position(|entry| entry.key.matches(key)) {
      // The answer served again is the newest, so an eviction takes the one served longest ago.
      let entry = self.entries.remove(at);
      let answer = (entry.body.clone(), entry.compressed.clone());
      self.entries.push(entry);
      PagePhases::note(phases.as_deref_mut(), |p| p.index_memo_hit = Some(true));
      return Ok(answer);
    }
    PagePhases::note(phases.as_deref_mut(), |p| p.index_memo_hit = Some(false));
    let build_started = Instant::now();
    let built = build(phases.as_deref_mut());
    PagePhases::record_lap(phases, build_started, |p| &mut p.index_build_ms);
    let (body, compressed) = built?;
    self.entries.push(IndexAnswerEntry {
      key: key.clone(),
      body: body.clone(),
      compressed: compressed.clone(),
    });
    if self.entries.len() > PAGE_BODY_MEMO_ENTRIES_PER_PAGE {
      self.entries.remove(0);
    }
    Ok((body, compressed))
  }
}

static INDEX_ANSWER_MEMO: LazyLock<Mutex<IndexAnswerMemo>> =
  LazyLock::new(|| Mutex::new(IndexAnswerMemo::default()));

/// The chat page. The access gate answers a request without the key before this runs, so the session data it renders
/// reaches an unlocked browser, or any browser when no access key is configured.
async fn index(State(state): State<Arc<AppState>>, request: Parts) -> Response {
  if let Some(answer) = preload_answer(&request.headers, &state.features.services.templating) {
    return answer;
  }
  let cfg = match state.config() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("ValueError", error.to_string()),
  };
  let credentials = match state.credentials() {
    Ok(credentials) => credentials,
    Err(error) => return responses::internal_error("ValueError", error.to_string()),
  };
  let auth_enabled = credentials.access_key().is_some();
  let session = session_query(&request);
  // The page reads the session row, its bootstrap, the sidebar rows and the rendered body, and a repeat request
  // re-checks the memo of each. One blocking task runs every check and the render, so the request pays one
  // blocking-pool round trip instead of one per piece.
  let submitted = Instant::now();
  let (rendered, mut phases, blocking_ended) = tokio::task::spawn_blocking(move || {
    let blocking_started = Instant::now();
    let mut phases = PagePhases {
      spawn_queue_ms: Some(duration_millis(blocking_started.duration_since(submitted))),
      ..Default::default()
    };
    let rendered = chat_page(&state, &request, cfg, auth_enabled, session, &mut phases);
    if let Err(error) = &rendered {
      phases.error = Some(error.kind.clone());
    }
    phases.total_blocking_ms = Some(duration_millis(blocking_started.elapsed()));
    (rendered, phases, Instant::now())
  })
  .await
  .expect("the chat page task does not panic");
  phases.blocking_return_ms = Some(duration_millis(blocking_ended.elapsed()));
  page_load::emit(&phases);
  match rendered {
    Ok(mut response) => {
      // The body answers a navigation without the preload header, so a cache keeps the page apart from the body-less
      // answer to a preload.
      response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("Service-Worker-Navigation-Preload"));
      response
    }
    Err(error) => responses::internal_error(&error.kind, error.detail),
  }
}

/// Build the chat page: the session row, its bootstrap, the sidebar rows and the rendered body.
///
/// Runs on the blocking pool, because every read it makes is a blocking store or template read.
fn chat_page(
  state: &Arc<AppState>,
  request: &Parts,
  cfg: Arc<CharlieBotConfig>,
  auth_enabled: bool,
  session: Option<String>,
  phases: &mut PagePhases,
) -> Result<Response, Failure> {
  let mut load_errors = Vec::new();
  let mut meta = None;
  let mut bootstrap = None;
  let mut clear_unread = None;
  let mut session_not_found = false;
  // A page opened without a session shows the first row's session, as `/?session=<first>` does, so the page answers
  // without a redirect. The shell (`?session=` with an empty value) names no session and embeds no sidebar rows: its
  // list comes from the listing route.
  let shell = session.as_deref() == Some("");
  let (session, first_row_error) = match session {
    None => {
      let started = Instant::now();
      let found = listing::first_page_row_id(&state.features.store);
      PagePhases::record(&mut phases.first_row_ms, started);
      match found {
        Ok(first) => (first, None),
        Err(error) => (None, Some(error)),
      }
    }
    named => (named, None),
  };
  if let Some(session_id) = session.as_deref().filter(|session_id| !session_id.is_empty()) {
    let meta_started = Instant::now();
    let row = state.features.store.get_session_cached_or_read_sync(session_id);
    PagePhases::record(&mut phases.session_meta_ms, meta_started);
    match row {
      Ok(Some(row)) => {
        let usage_owner = Arc::clone(&state.handles.get().usage);
        let live_started = Instant::now();
        let live = detail::live_state(&usage_owner, &state.features, &row);
        PagePhases::record(&mut phases.live_state_ms, live_started);
        let loaded = live.and_then(|live| {
          detail::page_bootstrap_timed(
            &PAGE_BOOTSTRAP_MEMO,
            &state.features.store,
            &state.features.hooks,
            &cfg,
            &row,
            &live,
            Some(&mut *phases),
          )
        });
        // The row identifies the open session whether or not its bootstrap loads: the page keeps showing it
        // after a failed load, and only the bootstrap fields stay out.
        meta = Some(row);
        match loaded {
          Ok(loaded) => {
            // The active row is marked read only when its bootstrap loaded; a failed load keeps
            // the unread mark.
            clear_unread = Some(session_id.to_string());
            phases.bootstrap_bytes = Some(loaded.text.len() as u64);
            bootstrap = Some(loaded);
          }
          Err(error) => {
            tracing::error!(session_id, error = %error, "load_session_data_failed");
            load_errors
              .push("Failed to load session data. Check server logs for details.".to_string());
          }
        }
      }
      Ok(None) => session_not_found = true,
      Err(error) => tracing::error!(session_id, error = %error, "get_session_failed"),
    }
  }

  // The sidebar rows. A failed first-row lookup is this page's failed listing: it leaves the page without rows.
  let listing_result = if let Some(error) = first_row_error {
    Err(error)
  } else if shell {
    Ok(Arc::new(NO_INITIAL_SESSIONS.to_string()))
  } else {
    let rows_started = Instant::now();
    listing::active_page_rows_timed(
      &state.features.store,
      &state.features.hooks,
      Some(&mut *phases),
    )
    .and_then(|page| {
      PagePhases::record(&mut phases.sidebar_rows_ms, rows_started);
      let text_started = Instant::now();
      listing::active_page_json_text_timed(
        &state.features.store,
        &page,
        clear_unread.as_deref(),
        session.as_deref(),
        &PAGE_ROWS_MEMO,
        Some(&mut *phases),
      )
      .inspect(|text| {
        PagePhases::record(&mut phases.sidebar_text_ms, text_started);
        phases.sidebar_bytes = Some(text.len() as u64);
      })
    })
  };
  let initial_sessions_json = match listing_result {
    Ok(text) => text,
    Err(error) => {
      tracing::error!(error = %error, "list_sessions_failed");
      load_errors.push("Failed to load sessions. Check server logs for details.".to_string());
      Arc::new("[]".to_string())
    }
  };

  let encoding = PageEncoding::for_request(&request.headers);
  phases.encoding = Some(encoding_name(encoding));
  let hostname = hostname()?;
  let build = |meta: Option<&SessionMetadata>,
               bootstrap: Option<&PageBootstrap>,
               load_errors: Vec<String>,
               phases: Option<&mut PagePhases>| {
    index_answer(
      state,
      request,
      &cfg,
      auth_enabled,
      &hostname,
      encoding,
      shell,
      session_not_found,
      meta,
      bootstrap,
      Arc::clone(&initial_sessions_json),
      load_errors,
      phases,
    )
  };
  let (body, compressed) = match (meta.as_ref(), bootstrap.as_ref()) {
    (Some(meta), Some(bootstrap)) => {
      let templating = Arc::clone(&state.features.services.templating);
      let globals_started = Instant::now();
      let globals =
        templating.render_globals(&state.features).map_err(|error| failure(error.kind(), error))?;
      PagePhases::record(&mut phases.render_globals_ms, globals_started);
      let key = IndexAnswerKey {
        revision: templating.revision(),
        encoding,
        method: request.method.as_str().to_string(),
        path: request.uri.path().to_string(),
        query: request.uri.query().unwrap_or("").to_string(),
        hostname: hostname.clone(),
        auth_enabled,
        session: session.clone().unwrap_or_default(),
        meta: meta.clone(),
        bootstrap_text: Arc::clone(&bootstrap.text),
        bootstrap_session: Arc::clone(&bootstrap.session),
        pending_draft: bootstrap.pending_draft.clone(),
        event_count: bootstrap.event_count.clone(),
        sidebar_text: Arc::clone(&initial_sessions_json),
        config: Arc::clone(&cfg),
        globals,
        load_errors: load_errors.clone(),
      };
      let memo_started = Instant::now();
      let mut memo = INDEX_ANSWER_MEMO.lock().expect("the index answer memo mutex is not poisoned");
      PagePhases::record(&mut phases.index_memo_wait_ms, memo_started);
      memo.answer(
        &key,
        |answer_phases| build(Some(meta.as_ref()), Some(bootstrap), load_errors, answer_phases),
        Some(&mut *phases),
      )?
    }
    _ => build(meta.as_deref(), bootstrap.as_ref(), load_errors, Some(&mut *phases))?,
  };
  phases.identity_bytes = Some(body.len() as u64);
  if let Some(compressed) = &compressed {
    phases.compressed_bytes = Some(compressed.bytes.len() as u64);
  }
  Ok(page_response(body, compressed, StatusCode::OK))
}

/// The chat page's answer for the values the request read: the context the template renders from, and the body.
///
/// The session's response value, its bootstrap fields and the backend facts are built here rather than in
/// [`chat_page`], so a request the answer memo answers builds none of them.
#[allow(clippy::too_many_arguments)]
fn index_answer(
  state: &Arc<AppState>,
  request: &Parts,
  cfg: &Arc<CharlieBotConfig>,
  auth_enabled: bool,
  hostname: &str,
  encoding: PageEncoding,
  shell: bool,
  session_not_found: bool,
  meta: Option<&SessionMetadata>,
  bootstrap: Option<&PageBootstrap>,
  sidebar_text: Arc<String>,
  load_errors: Vec<String>,
  phases: Option<&mut PagePhases>,
) -> Result<(Bytes, Option<PageCompressed>), Failure> {
  let mut active_session = Value::Null;
  let mut pending_draft = Value::Null;
  let mut event_count = Value::from(0);
  let mut bootstrap_text = None;
  if let Some(meta) = meta {
    active_session = session_metadata_shown(&state.features.store, meta);
    // A bootstrap that failed to load leaves only its own fields out; the session row itself still renders.
    if let Some(bootstrap) = bootstrap {
      let bootstrap_session =
        bootstrap.session.as_object().expect("a bootstrap session is an object");
      let active =
        active_session.as_object_mut().expect("session metadata serializes to an object");
      for name in [RUN_BACKEND, THINKING_SINCE] {
        if let Some(value) = bootstrap_session.get(name) {
          active.insert(name.to_string(), value.clone());
        }
      }
      pending_draft = bootstrap.pending_draft.clone();
      event_count = bootstrap.event_count.clone();
      bootstrap_text = Some(Arc::clone(&bootstrap.text));
    }
  }
  let default_backend_id = cfg
    .backends
    .new_session_backend()
    .ok_or_else(|| Failure::new(responses::CONFIG_ERROR_CLASS, MISSING_BACKEND_OPTION))?;
  let active_backend = active_backend_id(cfg, &active_session, &default_backend_id);
  let active_option = cfg.get_backend_option(active_backend);
  let backend_pools = cfg
    .backends
    .pools
    .iter()
    .map(|pool| json!({"id": pool.id, "label": pool.label}))
    .collect::<Vec<_>>();
  let labels = cfg.backends.session_labels();
  let picker_entries = cfg
    .backends
    .picker_entries()
    .into_iter()
    .map(|(id, label)| json!({"id": id, "label": label}))
    .collect::<Vec<_>>();
  let session_backend = active_session.get("backend").and_then(Value::as_str).unwrap_or_default();
  let active_pool_member = active_session.get(POOL_MEMBER_FIELD).cloned().unwrap_or(Value::Null);
  let active_native_model = active_session.get(NATIVE_MODEL).cloned().unwrap_or(Value::Null);
  let backend_compact = compact_facts(cfg, &state.features.hooks)?;
  let context = json!({
    "initial_sessions_json": INITIAL_SESSIONS_PLACEHOLDER,
    "session_bootstrap_json": SESSION_BOOTSTRAP_PLACEHOLDER,
    "for_you_rule": charliebot_store::for_you::page_rule(),
    "active_session": active_session,
    "shell": shell,
    "session_not_found": session_not_found,
    (PENDING_DRAFT_FIELD): pending_draft,
    (EVENT_COUNT_FIELD): event_count,
    "web_protocol": session_routes::WEB_PROTOCOL,
    "lazy_highlight": state.lazy_highlight,
    "backend_options": cfg.backends.options
      .iter()
      .map(|option| json!({"id": option.id, "label": option.label, "type": option.backend_type}))
      .collect::<Vec<_>>(),
    "backend_pools": backend_pools,
    "labels": labels,
    "picker_entries": picker_entries,
    "active_session_backend": session_backend,
    "active_pool_member": active_pool_member,
    "active_native_model": active_native_model,
    "backend_compact": Value::Object(backend_compact),
    "default_backend_id": default_backend_id,
    (detail::ACTIVE_BACKEND_FIELD): active_backend,
    (detail::ACTIVE_BACKEND_TYPE_FIELD): active_option.map_or("", |option| option.backend_type.as_str()),
    "load_errors": load_errors,
  });
  let runtime =
    PageRuntime::Index { cfg: Arc::clone(cfg), auth_enabled, sidebar_text, bootstrap_text };
  page_answer(state, request, "index.html", context, &runtime, encoding, hostname, phases)
}

/// The offline shell's worker script: the shell's worker source behind its config, the switch and the release version
/// the worker's store names. The browser checks the script on navigation, so `no-cache` keeps a stale copy from
/// outliving a release.
async fn offline_shell_worker(State(state): State<Arc<AppState>>, request: Parts) -> Response {
  let rendered = tokio::task::spawn_blocking(move || worker_script(&state, &request))
    .await
    .expect("rendering the worker script does not panic");
  match rendered {
    Ok(response) => response,
    Err(error) => responses::internal_error(&error.kind, error.detail),
  }
}

fn worker_script(state: &Arc<AppState>, request: &Parts) -> Result<Response, Failure> {
  let cfg = state.config().map_err(|error| failure("ValueError", error))?;
  let templating = Arc::clone(&state.features.services.templating);
  let version = templating.static_asset_version().map_err(|error| failure("OSError", error))?;
  let worker_config = json!({"version": version, "enabled": cfg.server.enable_offline_shell});
  let context = json!({"worker_config_json": worker_config.to_string()});
  let body = templating
    .render_page_template(
      &state.features,
      crate::inline_js::OFFLINE_SHELL_WORKER_TEMPLATE_NAME,
      &context,
      request,
    )
    .map_err(|error| failure(error.kind(), error))?;
  let mut response = Response::new(Body::from((*body).clone()));
  response
    .headers_mut()
    .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/javascript; charset=utf-8"));
  response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
  Ok(response)
}

async fn home_page(State(state): State<Arc<AppState>>, request: Parts) -> Response {
  let cfg = match state.config() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("ValueError", error.to_string()),
  };
  let probes = cfg.ui.home_services.iter().map(|service| {
    let url = service.url.clone();
    tokio::task::spawn_blocking(move || probe_home_service(&url))
  });
  let statuses = join_all(probes)
    .await
    .into_iter()
    .map(|probe| probe.expect("a home service probe does not panic"))
    .collect::<Vec<_>>();
  let services = cfg
    .ui
    .home_services
    .iter()
    .zip(statuses)
    .map(|(service, up)| home_service_value(service, up))
    .collect::<Vec<_>>();
  let mut destinations = vec![json!({
    "name": "Chat",
    "url": "/",
    "description": "The CharlieBot chat and session UI."
  })];
  // The host-auth card badges the count of cached rows that need the user and the open sudo requests. It reads no probe.
  let readers = state.features.hooks.sudo_request_readers();
  let host_auth_pending =
    match readers.and_then(|readers| (readers.home_pending_count)(&state.features)) {
      Ok(count) => count,
      Err(error) => return responses::internal_error("RuntimeError", format!("{error:#}")),
    };
  let gated = state
    .features
    .hooks
    .gated_home_cards()
    .iter()
    .filter(|(_, gate)| gate(&cfg))
    .map(|(card, _)| card);
  destinations.extend(state.features.hooks.home_cards().iter().chain(gated).map(|card| {
    let pending =
      if card.url == charliebot_compat::host_auth_page::PAGE_PATH { host_auth_pending } else { 0 };
    json!({"name": card.name, "url": card.url, "description": card.description, "pending": pending})
  }));
  render_page(
    state,
    request,
    "home.html",
    json!({"destinations": destinations, "services": services}),
    PageRuntime::Home,
    StatusCode::OK,
  )
  .await
}

/// The events viewer's finished answers, up to [`EVENTS_ANSWER_MEMO_ENTRIES`], each kept while every input that
/// shaped it still holds.
///
/// The viewer serializes its session row and renders its template on every request. A reader who comes back to the
/// same viewer asks for the body the page served a moment ago, and the row, the template globals and the request
/// line prove it. The body and its compressed form are kept whole, so a repeat request reads neither the row's
/// response value nor the engine.
#[derive(Default)]
struct EventsAnswerMemo {
  entries: Vec<EventsAnswerEntry>,
}

struct EventsAnswerEntry {
  key: EventsAnswerKey,
  body: Bytes,
  compressed: Option<PageCompressed>,
}

/// Every input that shapes one events viewer answer.
///
/// The session row is the one `get_session` answered, and it is that row's value the page rendered before this memo,
/// so a request whose row differs renders again. The row follows the store's own metadata cache window: the route
/// serves the row the store hands out, as it did before the memo. The template globals compare by value, as the render
/// memo compares them, so a reloaded config or credentials file still reaches the page.
#[derive(Clone, PartialEq)]
struct EventsAnswerKey {
  revision: u64,
  asset_version: String,
  hostname: String,
  encoding: PageEncoding,
  method: String,
  path: String,
  query: String,
  session_id: String,
  events_url: String,
  session: SessionMetadata,
  globals: Vec<TemplateGlobal>,
}

impl EventsAnswerMemo {
  /// The answer for these inputs, or the one `build` renders and this memo keeps.
  fn answer(
    &mut self,
    key: &EventsAnswerKey,
    build: impl FnOnce() -> Result<(Bytes, Option<PageCompressed>), Failure>,
  ) -> Result<(Bytes, Option<PageCompressed>), Failure> {
    if let Some(at) = self.entries.iter().position(|entry| entry.key == *key) {
      // The answer served again is the newest, so an eviction takes the one served longest ago.
      let entry = self.entries.remove(at);
      let answer = (entry.body.clone(), entry.compressed.clone());
      self.entries.push(entry);
      return Ok(answer);
    }
    let (body, compressed) = build()?;
    self.entries.push(EventsAnswerEntry {
      key: key.clone(),
      body: body.clone(),
      compressed: compressed.clone(),
    });
    if self.entries.len() > EVENTS_ANSWER_MEMO_ENTRIES {
      self.entries.remove(0);
    }
    Ok((body, compressed))
  }
}

static EVENTS_ANSWER_MEMO: LazyLock<Mutex<EventsAnswerMemo>> =
  LazyLock::new(|| Mutex::new(EventsAnswerMemo::default()));

/// The finished viewer answers one process keeps: a reader who moves between two sessions comes back to the viewer
/// it opened a moment ago, and a single slot would render it again on every switch.
const EVENTS_ANSWER_MEMO_ENTRIES: usize = 4;

async fn events_viewer(
  State(state): State<Arc<AppState>>,
  AxumPath(session_id): AxumPath<String>,
  request: Parts,
) -> Response {
  let session = match state.features.store.get_session(&session_id).await {
    Ok(Some(session)) => session,
    Ok(None) | Err(StoreError::NotFound(_)) => {
      return render_events_unavailable(
        state,
        request,
        session_id,
        StatusCode::NOT_FOUND,
        "missing",
      )
      .await;
    }
    Err(error) => {
      tracing::error!(session_id, error = %error, "get_session_failed");
      return render_events_unavailable(
        state,
        request,
        session_id,
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed",
      )
      .await;
    }
  };
  let rendered =
    tokio::task::spawn_blocking(move || events_page(&state, &request, &session_id, &session))
      .await
      .expect("the events viewer task does not panic");
  match rendered {
    Ok(response) => response,
    Err(error) => responses::internal_error(&error.kind, error.detail),
  }
}

/// The events viewer's answer for a session it can show.
///
/// A repeat request re-checks the session row and the template inputs, and then pays the page's context again: the
/// row's response value, the context object and the template render. The answer memo keeps the finished body beside
/// the inputs it read, so a request whose row and template inputs still hold serves that body without building the
/// row or rendering the page.
fn events_page(
  state: &Arc<AppState>,
  request: &Parts,
  session_id: &str,
  session: &SessionMetadata,
) -> Result<Response, Failure> {
  let templating = Arc::clone(&state.features.services.templating);
  let encoding = PageEncoding::for_request(&request.headers);
  let hostname = hostname()?;
  let asset_version =
    templating.static_asset_version().map_err(|error| failure("OSError", error))?;
  let globals =
    templating.render_globals(&state.features).map_err(|error| failure(error.kind(), error))?;
  let key = EventsAnswerKey {
    revision: templating.revision(),
    asset_version,
    hostname,
    encoding,
    method: request.method.as_str().to_string(),
    path: request.uri.path().to_string(),
    query: request.uri.query().unwrap_or("").to_string(),
    session_id: session_id.to_string(),
    events_url: route::fill(session_routes::SESSION_EVENTS_JSONL_PATH, &[session_id]),
    session: session.clone(),
    globals,
  };
  let answer = EVENTS_ANSWER_MEMO
    .lock()
    .expect("the events answer memo mutex is not poisoned")
    .answer(&key, || {
      let context = json!({
        "session": session_metadata_shown(&state.features.store, session),
        "session_id": key.session_id,
        "events_url": key.events_url,
      });
      page_answer(
        state,
        request,
        "events_viewer.html",
        context,
        &PageRuntime::Events,
        encoding,
        &key.hostname,
        None,
      )
    })?;
  Ok(page_response(answer.0, answer.1, StatusCode::OK))
}

/// The events page's answer for a session it cannot show: the page keeps its top bar and states the outcome in its own
/// words, so a page request never answers with the API's JSON. `reason` is the template's word for the outcome, so the
/// page names the reader's next step instead of the store's failure.
async fn render_events_unavailable(
  state: Arc<AppState>,
  request: Parts,
  session_id: String,
  status: StatusCode,
  reason: &'static str,
) -> Response {
  let context = json!({"unavailable": reason, "session_id": session_id});
  render_page(state, request, "events_viewer.html", context, PageRuntime::Events, status).await
}

enum PageRuntime {
  Index {
    cfg: Arc<CharlieBotConfig>,
    auth_enabled: bool,
    sidebar_text: Arc<String>,
    /// The session bootstrap JSON text, or `None` for a page without one.
    bootstrap_text: Option<Arc<String>>,
  },
  Home,
  Events,
}

impl PageRuntime {
  /// The values the page carries as placeholders, as `(placeholder, text)` pairs for the finished page.
  fn substitutions(&self) -> Vec<(&'static str, &str)> {
    match self {
      Self::Index { sidebar_text, bootstrap_text, .. } => vec![
        (INITIAL_SESSIONS_PLACEHOLDER, sidebar_text.as_str()),
        (
          SESSION_BOOTSTRAP_PLACEHOLDER,
          bootstrap_text.as_deref().map_or(NO_SESSION_BOOTSTRAP, String::as_str),
        ),
      ],
      Self::Home | Self::Events => Vec::new(),
    }
  }
}

async fn render_page(
  state: Arc<AppState>,
  request: Parts,
  name: &'static str,
  context: Value,
  runtime: PageRuntime,
  status: StatusCode,
) -> Response {
  let rendered = tokio::task::spawn_blocking(move || {
    render_page_blocking(&state, &request, name, context, runtime, status)
  })
  .await
  .expect("rendering a page does not panic");
  match rendered {
    Ok(response) => response,
    Err(error) => responses::internal_error(&error.kind, error.detail),
  }
}

/// Render one page's body in the blocking pool: the blocking half of [`render_page`], so a handler that owns more
/// blocking work renders the page in the same round trip.
fn render_page_blocking(
  state: &Arc<AppState>,
  request: &Parts,
  name: &'static str,
  context: Value,
  runtime: PageRuntime,
  status: StatusCode,
) -> Result<Response, Failure> {
  let encoding = PageEncoding::for_request(&request.headers);
  let hostname = hostname()?;
  let (body, compressed) =
    page_answer(state, request, name, context, &runtime, encoding, &hostname, None)?;
  Ok(page_response(body, compressed, status))
}

/// One page's body, from the template and the body memo, with the values the page reads from the state it runs in.
#[allow(clippy::too_many_arguments)]
fn page_answer(
  state: &Arc<AppState>,
  request: &Parts,
  name: &'static str,
  mut context: Value,
  runtime: &PageRuntime,
  encoding: PageEncoding,
  hostname: &str,
  mut phases: Option<&mut PagePhases>,
) -> Result<(Bytes, Option<PageCompressed>), Failure> {
  let templating = Arc::clone(&state.features.services.templating);
  let object = context.as_object_mut().expect("a page context is a JSON object");
  object.insert("hostname".to_string(), Value::String(hostname.to_string()));
  match runtime {
    PageRuntime::Index { cfg, auth_enabled, .. } => {
      let asset_version =
        templating.static_asset_version().map_err(|error| failure("OSError", error))?;
      object
        .insert("sessions_root".to_string(), Value::String(paths::display(&cfg.sessions_dir())));
      object.insert("version".to_string(), Value::String(templating.git_version().to_string()));
      object.insert(STATIC_ASSET_VERSION_KEY.to_string(), Value::String(asset_version));
      object.insert("auth_enabled".to_string(), Value::Bool(*auth_enabled));
    }
    PageRuntime::Home | PageRuntime::Events => {
      let asset_version =
        templating.static_asset_version().map_err(|error| failure("OSError", error))?;
      object.insert(STATIC_ASSET_VERSION_KEY.to_string(), Value::String(asset_version));
    }
  }
  let template_started = Instant::now();
  let template_html = templating
    .render_page_template(&state.features, name, &context, request)
    .map_err(|error| failure(error.kind(), error));
  PagePhases::record_lap(phases.as_deref_mut(), template_started, |p| &mut p.template_render_ms);
  let template_html = template_html?;
  let (sidebar_text, bootstrap_text) = match runtime {
    PageRuntime::Index { sidebar_text, bootstrap_text, .. } => {
      (Some(sidebar_text), bootstrap_text.as_ref())
    }
    PageRuntime::Home | PageRuntime::Events => (None, None),
  };
  page_body(
    name,
    &template_html,
    &runtime.substitutions(),
    sidebar_text,
    bootstrap_text,
    encoding,
    phases,
  )
}

/// Wrap a finished page body in the response at `status`, with its compressed form when one is given.
///
/// For a body at or above the transport's minimum size, the compressed form travels with its own headers here
/// instead of under the transport gzip; the transport passes a response that already sets `Content-Encoding`
/// through untouched.
fn page_response(body: Bytes, compressed: Option<PageCompressed>, status: StatusCode) -> Response {
  let mut builder = Response::builder()
    .status(status)
    .header(header::CONTENT_TYPE, mimetypes::with_utf8_charset(TEXT_HTML));
  let served = match compressed {
    Some(compressed) => {
      builder = builder
        .header(header::CONTENT_LENGTH, compressed.bytes.len())
        .header(header::CONTENT_ENCODING, compressed.encoding.content_encoding())
        .header(header::VARY, HeaderValue::from_static(ACCEPT_ENCODING))
        .header(header::ETAG, compressed.tag);
      compressed.bytes
    }
    None => {
      builder = builder.header(header::CONTENT_LENGTH, body.len());
      body
    }
  };
  let mut response = builder.body(Body::from(served)).expect("a page response builds");
  // `no-store` names this body as a page: a page must never come out of a cache, because it names the static asset
  // version it was built against and an older body runs an older script. The transport's entity-tag layer, outside
  // this one, replaces the marker with `no-cache` and the body's tag, so every navigation still reaches the server and
  // an unchanged body costs a `304` instead of a transfer.
  response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
  response
}

fn home_service_value(service: &HomeService, up: bool) -> Value {
  json!({
    "name": service.name,
    "description": service.description,
    "url": service.url,
    "status": if up { "up" } else { "down" },
  })
}

fn probe_home_service(url: &str) -> bool {
  let Ok(parsed) = url.parse::<Uri>() else { return false };
  let Some(host) = parsed.host() else { return false };
  let port =
    parsed.port_u16().unwrap_or(if parsed.scheme_str() == Some("https") { 443 } else { 80 });
  let Ok(addresses) = (host, port).to_socket_addrs() else { return false };
  addresses
    .into_iter()
    .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok())
}

fn session_query(request: &Parts) -> Option<String> {
  let mut session = None;
  let non_empty_query_parts =
    request.uri.query().unwrap_or_default().split('&').filter(|part| !part.is_empty());
  for part in non_empty_query_parts {
    let (name, value) = part.split_once('=').unwrap_or((part, ""));
    if decode_query_component(name) == "session" {
      session = Some(decode_query_component(value));
    }
  }
  session
}

fn decode_query_component(value: &str) -> String {
  percent_decode_str(&value.replace('+', " ")).decode_utf8_lossy().into_owned()
}

fn hostname() -> Result<String, Failure> {
  nix::unistd::gethostname().map_err(|error| failure("OSError", error))?.into_string().map_err(
    |name| {
      failure("UnicodeDecodeError", format!("host name is not UTF-8: {}", name.to_string_lossy()))
    },
  )
}

fn failure(kind: &str, detail: impl ToString) -> Failure {
  Failure { kind: kind.to_string(), detail: detail.to_string() }
}

/// The backend the page shows as active. A session on a `backends.pools` id stays on that id even while a run records
/// the member it resolved to in `run_backend`; every other session shows the live run's backend when one exists.
fn active_backend_id<'a>(
  cfg: &CharlieBotConfig,
  session: &'a Value,
  default_backend: &'a str,
) -> &'a str {
  let session_backend =
    session.get("backend").and_then(Value::as_str).filter(|backend| !backend.is_empty());
  if let Some(backend) = session_backend.filter(|backend| cfg.backends.pool(backend).is_some()) {
    return backend;
  }
  session
    .get(RUN_BACKEND)
    .and_then(Value::as_str)
    .filter(|backend| !backend.is_empty())
    .or(session_backend)
    .unwrap_or(default_backend)
}

/// `_compact_facts`: per configured backend type, whether manual compaction runs and the hint.
fn compact_facts(
  cfg: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> Result<Map<String, Value>, Failure> {
  let mut facts = Map::new();
  for option in &cfg.backends.options {
    let registration = registry.backend_type_of(&option.backend_type).ok_or_else(|| {
      failure("KeyError", format!("backend type {:?} is not registered", option.backend_type))
    })?;
    let traits = registration.traits;
    facts.insert(
      option.backend_type.clone(),
      json!({"manual": traits.manual_compact, "hint": traits.compact_hint}),
    );
  }
  Ok(facts)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::auth::ACCESS_KEY_COOKIE;
  use crate::composition::{PAGE_STATE, composed_app_at};
  use crate::routes::asset_version::ASSET_VERSION_HEADER;
  use crate::routes::page_memos::PageBodyMemo;
  use axum::body::to_bytes;
  use axum::http::{Method, Request};
  use charliebot_compat::compression::{
    CompressedEncoding, coded_entity_tag, entity_tag, gzip_level_one,
  };
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use flate2::read::GzDecoder;
  use http_body_util::BodyExt;
  use std::io::Read;
  use tower::ServiceExt;
  use tower::util::BoxCloneSyncService;

  pub(super) type TestApp = BoxCloneSyncService<Request<Body>, Response, std::convert::Infallible>;

  fn gunzip(body: &[u8]) -> String {
    let mut decoded = String::new();
    GzDecoder::new(body).read_to_string(&mut decoded).expect("a gzip page body decodes");
    decoded
  }

  /// A page body that grew pages past the transport's minimum size.
  fn page_html() -> String {
    "a chat page body ".repeat(200)
  }

  fn label_config() -> CharlieBotConfig {
    use charliebot_core::config::{
      BackendOption, BackendsConfig, CallsConfig, PathsConfig, PoolConfig, PoolMember, PoolRule,
      Sections, ServerConfig, TelegramConfig, UiConfig,
    };
    CharlieBotConfig {
      charliebot_home: std::path::PathBuf::from("/synthetic/home"),
      headless_chrome_bin: "/synthetic/bin/chrome".to_string(),
      timezone: "UTC".to_string(),
      server: ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 18650,
        subprocess_buffer_limit_mb: 1,
        session_memory_max_mb: 0,
        session_swap_max_mb: 0,
        public_url: None,
        session_tasks_max: 0,
        min_free_disk_gib: 0,
        enable_session_cpu_weight: true,
        enable_session_io_weight: true,
        enable_local_work_guard: false,
        backend_check_exempt_files: Vec::new(),
        enable_foreground_guard_alert: false,
        enable_offline_shell: false,
      },
      paths: PathsConfig {
        workspace_dirs: Vec::new(),
        worktree_dir: "/synthetic/worktrees".to_string(),
        scratch_dir: "/synthetic/scripts".to_string(),
      },
      backends: BackendsConfig {
        routing: None,
        options: vec![BackendOption {
          id: "claude-opus-5".to_string(),
          label: "CC · Opus 5".to_string(),
          model: "claude-opus-5".to_string(),
          prompt_overlay: None,
          billing: None,
          backend_type: "synthetic".to_string(),
          type_fields: Default::default(),
          visible: true,
        }],
        pools: vec![PoolConfig {
          id: "auto".to_string(),
          label: "Auto".to_string(),
          rule: PoolRule::Priority,
          members: vec![PoolMember { backend: "claude-opus-5".to_string() }],
          visible: true,
        }],
        calls: CallsConfig::default(),
      },
      ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
      telegram: TelegramConfig { chat_id: None },
      remote_run: charliebot_core::config::RemoteRunConfig::default(),
      github: Default::default(),
      linear: Default::default(),
      accounts: charliebot_core::accounts::AccountsConfig::default(),
      sections: Sections::default(),
    }
  }

  /// The View check reads a page's session with `route::session_params`, which the page server's `session_query` must
  /// keep answering the same way: the last `session` value, decoded.
  #[test]
  fn the_page_opens_the_session_that_the_view_check_reads() {
    for query in
      ["session=a&session=b", "%73ession=a+b&tab=1", "tab=1&session=a", "session=", "tab=1"]
    {
      let request =
        Request::builder().uri(format!("/?{query}")).body(()).expect("the test request builds");
      let (parts, ()) = request.into_parts();
      assert_eq!(session_query(&parts), route::session_params(query).pop(), "{query}");
    }
  }

  #[test]
  fn a_pool_session_stays_active_while_a_run_records_its_member() {
    let cfg = label_config();
    let pooled =
      json!({"backend": "auto", "run_backend": "claude-opus-5", "pool_member": "claude-opus-5"});
    assert_eq!(active_backend_id(&cfg, &pooled, "claude-opus-5"), "auto");

    let pinned = json!({"backend": "claude-opus-5", "run_backend": "claude-fable-5"});
    assert_eq!(
      active_backend_id(&cfg, &pinned, "claude-opus-5"),
      "claude-fable-5",
      "a live run's backend still wins"
    );

    assert_eq!(active_backend_id(&cfg, &json!({}), "synthetic-default"), "synthetic-default");
  }

  /// A repeat page request serves the answer the memo kept, and a moved input renders again.
  #[test]
  fn a_repeat_page_answer_is_served_until_an_input_moves() {
    use charliebot_store::metadata::TaskProfile;

    let config = Arc::new(label_config());
    let meta = Arc::new(SessionMetadata::new("synthetic", "Memo page", TaskProfile::Manager));
    let bootstrap_text = Arc::new("{\"messages\":[]}".to_string());
    let bootstrap_session = Arc::new(json!({"run_backend": null}));
    let sidebar = Arc::new("{}".to_string());
    let key = |sidebar: &Arc<String>, encoding, globals: Vec<TemplateGlobal>| IndexAnswerKey {
      revision: 1,
      encoding,
      method: "GET".to_string(),
      path: "/".to_string(),
      query: "session=synthetic".to_string(),
      hostname: "host".to_string(),
      auth_enabled: false,
      session: "synthetic".to_string(),
      meta: meta.clone(),
      bootstrap_text: Arc::clone(&bootstrap_text),
      bootstrap_session: Arc::clone(&bootstrap_session),
      pending_draft: Value::Null,
      event_count: Value::from(0),
      sidebar_text: Arc::clone(sidebar),
      config: Arc::clone(&config),
      globals,
      load_errors: Vec::new(),
    };
    fn answer(memo: &mut IndexAnswerMemo, key: &IndexAnswerKey, builds: &mut usize) -> Bytes {
      memo
        .answer(
          key,
          |_| {
            *builds += 1;
            Ok((Bytes::from_static(b"page body"), None))
          },
          None,
        )
        .unwrap()
        .0
    }

    let mut memo = IndexAnswerMemo::default();
    let mut builds = 0;
    assert_eq!(
      answer(&mut memo, &key(&sidebar, PageEncoding::Gzip, Vec::new()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 1);
    assert_eq!(
      answer(&mut memo, &key(&sidebar, PageEncoding::Gzip, Vec::new()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 1, "a repeat request serves the answer the memo kept");

    assert_eq!(
      answer(&mut memo, &key(&sidebar, PageEncoding::Identity, Vec::new()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 2, "another encoding renders its own body");

    let moved_sidebar = Arc::new("{\"name\":[]}".to_string());
    assert_eq!(
      answer(&mut memo, &key(&moved_sidebar, PageEncoding::Gzip, Vec::new()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 3, "a moved sidebar renders again");

    let globals = || {
      vec![(
        "voice_backends",
        charliebot_services::templating::TemplateValue::from_serialize(json!(["code-server"])),
      )]
    };
    assert_eq!(
      answer(&mut memo, &key(&sidebar, PageEncoding::Gzip, globals()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 4, "a changed template global renders again");
    assert_eq!(
      answer(&mut memo, &key(&sidebar, PageEncoding::Gzip, globals()), &mut builds),
      Bytes::from_static(b"page body")
    );
    assert_eq!(builds, 4, "the same globals serve the answer the memo kept");
  }

  /// A repeat events viewer request serves the answer the memo kept, and a moved row renders again.
  #[test]
  fn a_repeat_events_answer_is_served_until_the_row_moves() {
    use charliebot_store::metadata::TaskProfile;

    let session = SessionMetadata::new("synthetic", "Events page", TaskProfile::Manager);
    let key = |session: &SessionMetadata, encoding| EventsAnswerKey {
      revision: 1,
      asset_version: "v1".to_string(),
      hostname: "host".to_string(),
      encoding,
      method: "GET".to_string(),
      path: "/sessions/synthetic/events".to_string(),
      query: String::new(),
      session_id: "synthetic".to_string(),
      events_url: "/api/sessions/synthetic/events.jsonl".to_string(),
      session: session.clone(),
      globals: Vec::new(),
    };
    fn answer(memo: &mut EventsAnswerMemo, key: &EventsAnswerKey, builds: &mut usize) -> Bytes {
      memo
        .answer(key, || {
          *builds += 1;
          Ok((Bytes::from_static(b"events body"), None))
        })
        .unwrap()
        .0
    }

    let mut memo = EventsAnswerMemo::default();
    let mut builds = 0;
    assert_eq!(
      answer(&mut memo, &key(&session, PageEncoding::Gzip), &mut builds),
      Bytes::from_static(b"events body")
    );
    assert_eq!(builds, 1);
    assert_eq!(
      answer(&mut memo, &key(&session, PageEncoding::Gzip), &mut builds),
      Bytes::from_static(b"events body")
    );
    assert_eq!(builds, 1, "a repeat request serves the answer the memo kept");

    assert_eq!(
      answer(&mut memo, &key(&session, PageEncoding::Identity), &mut builds),
      Bytes::from_static(b"events body")
    );
    assert_eq!(builds, 2, "another encoding renders its own body");

    let renamed = SessionMetadata::new("synthetic", "Renamed page", TaskProfile::Manager);
    assert_eq!(
      answer(&mut memo, &key(&renamed, PageEncoding::Gzip), &mut builds),
      Bytes::from_static(b"events body")
    );
    assert_eq!(builds, 3, "a moved session row renders again");
  }

  #[tokio::test]
  async fn a_gzip_client_gets_the_compressed_page_with_the_transport_headers() {
    let html = page_html();
    let tag = coded_entity_tag(&entity_tag(html.as_bytes()), CompressedEncoding::Gzip);
    let compressed = PageCompressed {
      encoding: CompressedEncoding::Gzip,
      bytes: Bytes::from(gzip_level_one(html.as_bytes())),
      tag: tag.clone(),
    };
    let (parts, body) =
      page_response(Bytes::from(html.clone()), Some(compressed), StatusCode::OK).into_parts();
    let headers = parts.headers;
    assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
    assert_eq!(headers[header::VARY], "Accept-Encoding");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
      headers[header::ETAG],
      tag.as_str(),
      "the gzip form names the page's identity tag with gzip"
    );
    let compressed = body.collect().await.expect("a page body collects").to_bytes();
    assert_eq!(
      headers[header::CONTENT_LENGTH].to_str().expect("a length header is text"),
      compressed.len().to_string()
    );
    assert_eq!(gunzip(&compressed), html);
  }

  #[tokio::test]
  async fn a_zstd_client_gets_the_memo_smaller_form_under_its_own_header() {
    let html = page_html();
    let compressed = PageCompressed {
      encoding: CompressedEncoding::Zstd,
      bytes: Bytes::from(charliebot_compat::compression::zstd_data_memo_body(html.as_bytes())),
      tag: coded_entity_tag(&entity_tag(html.as_bytes()), CompressedEncoding::Zstd),
    };
    let (parts, body) =
      page_response(Bytes::from(html.clone()), Some(compressed), StatusCode::OK).into_parts();
    let headers = parts.headers;
    assert_eq!(headers[header::CONTENT_ENCODING], "zstd");
    assert_eq!(headers[header::VARY], "Accept-Encoding");
    let served = body.collect().await.expect("a page body collects").to_bytes();
    assert_eq!(
      headers[header::CONTENT_LENGTH].to_str().expect("a length header is text"),
      served.len().to_string()
    );
    let decoded = zstd::decode_all(served.as_ref()).expect("a zstd page body decodes");
    assert_eq!(String::from_utf8(decoded).expect("the page body is UTF-8"), html);
  }

  #[test]
  fn the_encoding_follows_the_accept_encoding_weights() {
    let headers = |value: &'static str| {
      let mut headers = HeaderMap::new();
      headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
      headers
    };
    assert_eq!(PageEncoding::for_request(&headers("")), PageEncoding::Identity);
    assert_eq!(PageEncoding::for_request(&headers("gzip")), PageEncoding::Gzip);
    assert_eq!(
      PageEncoding::for_request(&headers("gzip, deflate, br, zstd")),
      PageEncoding::Brotli
    );
    assert_eq!(PageEncoding::for_request(&headers("zstd;q=0.5, gzip;q=1")), PageEncoding::Gzip);
    assert_eq!(PageEncoding::for_request(&headers("gzip;q=0, zstd")), PageEncoding::Zstd);
    assert_eq!(PageEncoding::for_request(&headers("gzip;q=0")), PageEncoding::Identity);
  }

  #[tokio::test]
  async fn a_client_that_forbids_gzip_takes_the_identity_page_from_both_layers() {
    let template = Arc::new(page_html());
    let plain_app = axum::Router::new()
      .route(
        "/",
        axum::routing::get({
          let template = Arc::clone(&template);
          move |req: Request<Body>| async move {
            let mut memo = PageBodyMemo::default();
            let encoding = PageEncoding::for_request(req.headers());
            let (body, compressed) =
              memo.body("home.html", &template, &[], None, None, encoding, None).unwrap();
            page_response(body, compressed, StatusCode::OK)
          }
        }),
      )
      .layer(axum::middleware::from_fn(crate::gzip::layer));

    let send = |app: axum::Router, accept_encoding: &'static str| async move {
      app
        .oneshot(
          Request::builder()
            .method(Method::GET)
            .uri("/")
            .header(header::ACCEPT_ENCODING, accept_encoding)
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap()
    };

    let forbidden = send(plain_app, "gzip;q=0").await;
    assert!(forbidden.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body_text(forbidden).await, *template);

    let passthrough_app = axum::Router::new()
      .route(
        "/",
        axum::routing::get({
          let template = Arc::clone(&template);
          move || async move {
            page_response(Bytes::from(template.as_str().to_string()), None, StatusCode::OK)
          }
        }),
      )
      .layer(axum::middleware::from_fn(crate::gzip::layer));

    let transport_forbidden = send(passthrough_app.clone(), "gzip;q=0").await;
    assert!(transport_forbidden.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body_text(transport_forbidden).await, *template);

    let transport_gzip = send(passthrough_app.clone(), "gzip").await;
    assert_eq!(transport_gzip.headers()[header::CONTENT_ENCODING], "gzip");

    let transport_zstd = send(passthrough_app, "gzip, zstd").await;
    assert_eq!(transport_zstd.headers()[header::CONTENT_ENCODING], "zstd");
  }

  #[tokio::test]
  async fn the_memo_keeps_each_clients_form_of_one_body() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(page_html());
    let (plain, none) =
      memo.body("home.html", &template, &[], None, None, PageEncoding::Identity, None).unwrap();
    assert!(none.is_none(), "an identity client gets no compressed form");
    let (_, gzip) =
      memo.body("home.html", &template, &[], None, None, PageEncoding::Gzip, None).unwrap();
    let (_, zstd) =
      memo.body("home.html", &template, &[], None, None, PageEncoding::Zstd, None).unwrap();
    let gzip = gzip.expect("a gzip client gets the gzip form");
    let zstd = zstd.expect("a zstd client gets the zstd form");
    assert_eq!(gzip.encoding, CompressedEncoding::Gzip);
    assert_eq!(zstd.encoding, CompressedEncoding::Zstd);
    assert_eq!(gunzip(&gzip.bytes), String::from_utf8(plain.to_vec()).unwrap());
    assert!(zstd.bytes.len() < gzip.bytes.len(), "the zstd form is smaller than the gzip form");
  }

  #[tokio::test]
  async fn an_identity_client_gets_the_page_uncompressed() {
    let html = page_html();
    let (parts, body) = page_response(Bytes::from(html.clone()), None, StatusCode::OK).into_parts();
    let headers = parts.headers;
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    let served = body.collect().await.expect("a page body collects").to_bytes();
    assert_eq!(
      headers[header::CONTENT_LENGTH].to_str().expect("a length header is text"),
      served.len().to_string()
    );
    assert_eq!(served, Bytes::from(html));
  }

  #[test]
  fn a_page_response_carries_the_status_its_caller_names() {
    let response = page_response(Bytes::from(page_html()), None, StatusCode::NOT_FOUND);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
  }

  #[test]
  fn a_navigation_preload_gets_no_body_naming_the_build_and_a_plain_navigation_gets_no_special_answer()
   {
    let mut preload = HeaderMap::new();
    preload.insert(NAVIGATION_PRELOAD, HeaderValue::from_static("true"));
    let repo_root = tempfile::tempdir().expect("temporary repo root");
    let templating = Templating::new(repo_root.path(), repo_root.path(), &[], None);
    let answer =
      preload_answer(&preload, &templating).expect("a preload is answered without the page");
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    let version = templating.static_asset_version().expect("the version reads the empty tree");
    assert_eq!(answer.headers()[ASSET_VERSION_HEADER], version.as_str());
    assert!(preload_answer(&HeaderMap::new(), &templating).is_none());
  }

  /// The index head script declares `FOR_YOU_RULE` from the context's `for_you_rule`, which `index_answer` sets from the
  /// store's rule. A page without the declaration gives the For-you view no rule, so it shows no row.
  #[test]
  fn the_index_page_declares_the_store_for_you_rule() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the crate lies under the repo");
    let template = std::fs::read_to_string(repo_root.join("web/templates/index.html"))
      .expect("the index template reads");
    assert!(template.contains("const FOR_YOU_RULE = {{ for_you_rule|tojson }};"));
  }

  /// The page's label table carries each pool and member pair and each option, so the browser reads the one label
  /// form `BackendsConfig::session_model_label` writes.
  #[test]
  fn the_index_page_declares_the_backend_label_table() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the crate lies under the repo");
    let template = std::fs::read_to_string(repo_root.join("web/templates/index.html"))
      .expect("the index template reads");
    assert!(template.contains("const BACKEND_LABELS = {{ labels|tojson }};"));

    let labels = label_config().backends.session_labels();
    assert_eq!(labels["auto"][""], ["Auto".to_string(), "Auto".to_string()]);
    assert_eq!(
      labels["auto"]["claude-opus-5"],
      ["Auto → CC · Opus 5".to_string(), "Auto → Opus 5".to_string()]
    );
    assert_eq!(labels["claude-opus-5"][""], ["CC · Opus 5".to_string(), "Opus 5".to_string()]);
  }

  /// The access key the composed test app's `credentials.yaml` names.
  pub(super) const TEST_ACCESS_KEY: &str = "synthetic-access-key";

  /// The name of the session the composed test app's store holds.
  const SYNTHETIC_SESSION_NAME: &str = "synthetic session";

  /// A navigation to `path`, carrying the access key as the cookie a browser that unlocked holds when `key` is set.
  pub(super) fn page_request(path: &str, key: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
      .method(Method::GET)
      .uri(path)
      .header(header::ACCEPT, "text/html,application/xhtml+xml");
    if let Some(key) = key {
      request = request.header(header::COOKIE, format!("{ACCESS_KEY_COOKIE}={key}"));
    }
    request.body(Body::empty()).expect("the request builds")
  }

  /// A JSON request to `path` with no credential.
  fn api_request(path: &str) -> Request<Body> {
    Request::builder()
      .method(Method::GET)
      .uri(path)
      .header(header::ACCEPT, "application/json")
      .body(Body::empty())
      .expect("the request builds")
  }

  /// The composed app over a home whose access key is [`TEST_ACCESS_KEY`], with one session in its store.
  pub(super) async fn gated_app_with_session(home: &tempfile::TempDir) -> (TestApp, String) {
    gated_app_with_session_at(home, &checkout_root()).await
  }

  /// [`gated_app_with_session`] over the checkout at `repo_root`, so a test can serve a synthetic template tree.
  pub(super) async fn gated_app_with_session_at(
    home: &tempfile::TempDir,
    repo_root: &std::path::Path,
  ) -> (TestApp, String) {
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {TEST_ACCESS_KEY}\n"),
    )
    .expect("the credentials file");
    std::fs::write(
      home.path().join("config.yaml"),
      "backends:\n  options:\n    - {id: synthetic-claude, label: Synthetic, type: cc-claude, model: claude-opus-5}\n  calls:\n    new_session: synthetic-claude\n",
    )
    .expect("the config file");
    let (app, features) = composed_app_at(home.path(), repo_root);
    let meta = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(SYNTHETIC_SESSION_NAME.to_string()),
          backend: Some("synthetic-claude".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session node");
    (app, meta.id)
  }

  /// This repository's checkout root, the templates the composed app renders by default.
  fn checkout_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
  }

  /// Whether `text` holds a UUID in its 8-4-4-4-12 hexadecimal form.
  fn contains_uuid(text: &str) -> bool {
    text.as_bytes().windows(36).any(|window| {
      window.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
      })
    })
  }

  pub(super) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
  }

  #[tokio::test]
  async fn a_page_request_without_the_key_gets_the_unlock_flow_and_no_session_data() {
    let home = tempfile::tempdir().expect("a temporary home");
    let (app, session_id) = gated_app_with_session(&home).await;
    let pages = [
      "/".to_string(),
      "/?session=".to_string(),
      "/?session=x".to_string(),
      "/?session=00000000-0000-0000-0000-000000000000".to_string(),
      format!("/?session={session_id}"),
      "/home".to_string(),
      format!("/sessions/{session_id}/events"),
      "/token-usage".to_string(),
      "/host-auth".to_string(),
      "/diff".to_string(),
    ];
    for path in pages {
      let response =
        app.clone().oneshot(page_request(&path, None)).await.expect("the gate answers");
      assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
      assert!(response.headers().get(header::LOCATION).is_none(), "{path} names a redirect target");
      let body = body_text(response).await;
      assert!(!body.contains("INITIAL_SESSIONS"), "{path} embeds the sidebar");
      assert!(!body.contains(&session_id), "{path} names the session");
      assert!(!body.contains(SYNTHETIC_SESSION_NAME), "{path} shows the session's name");
      assert!(!contains_uuid(&body), "{path} carries a UUID");
    }
    let data = [
      "/api/sessions/".to_string(),
      format!("/api/sessions/{session_id}/bootstrap"),
      format!("/api/sessions/{session_id}/events"),
      format!("/api/sessions/{session_id}/plans"),
      "/api/host-auth/status".to_string(),
      "/absolute_filepath/etc/hostname".to_string(),
    ];
    for path in data {
      let response = app.clone().oneshot(api_request(&path)).await.expect("the gate answers");
      assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
      let body = body_text(response).await;
      assert_eq!(body, r#"{"detail": "Unauthorized"}"#, "{path}");
    }
  }

  /// An unlocked browser's chat page embeds the open session, and the events viewer answers. The first render of a
  /// process reads the checkout's templates, the chat page's script tail and its static tree, and runs git for the
  /// version, so the test takes disk and process time the unit-test time bound does not fit. It runs in Integration.
  #[tokio::test]
  #[ignore = "integration"]
  async fn an_unlocked_browser_gets_the_chat_page_and_its_session() {
    let _page_state = PAGE_STATE.read().await;
    let home = tempfile::tempdir().expect("a temporary home");
    let (app, session_id) = gated_app_with_session(&home).await;
    let response = app
      .clone()
      .oneshot(page_request(&format!("/?session={session_id}"), Some(TEST_ACCESS_KEY)))
      .await
      .expect("the chat page answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(body.contains("INITIAL_SESSIONS"), "the sidebar is embedded");
    assert!(body.contains(&session_id), "the open session is named");
    assert!(body.contains(SYNTHETIC_SESSION_NAME), "the open session's name is shown");
    assert!(
      body.contains("data-session-not-found=\"false\"")
        || body.contains("data-session-not-found=false"),
      "an open session is not marked missing"
    );

    // The root answers the same page with no redirect: the client names the session in the address bar.
    let response = app
      .clone()
      .oneshot(page_request("/", Some(TEST_ACCESS_KEY)))
      .await
      .expect("the root answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::LOCATION).is_none(), "the root names a redirect target");
    assert_eq!(body_text(response).await, body);

    let response = app
      .clone()
      .oneshot(page_request("/?session=missing-session", Some(TEST_ACCESS_KEY)))
      .await
      .expect("the missing session page answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(
      body.contains("data-session-not-found=\"true\"")
        || body.contains("data-session-not-found=true"),
      "the page identifies the missing session"
    );

    let response = app
      .oneshot(page_request(&format!("/sessions/{session_id}/events"), Some(TEST_ACCESS_KEY)))
      .await
      .expect("the events viewer answers");
    assert_eq!(response.status(), StatusCode::OK);
  }

  /// Whether an event field carries a set value: `Some(..)` rather than `None`.
  fn is_set(field: &str) -> bool {
    field.starts_with("Some(")
  }

  /// The `u64` inside a `Some(n)` field value.
  fn some_number(field: &str) -> u64 {
    field
      .trim_start_matches("Some(")
      .trim_end_matches(')')
      .parse()
      .unwrap_or_else(|_| panic!("not a Some(number) field: {field}"))
  }

  /// One field of a recorded event.
  fn phase<'a>(event: &'a std::collections::BTreeMap<String, String>, name: &str) -> &'a str {
    event.get(name).unwrap_or_else(|| panic!("the page_load_phases event has no {name}")).as_str()
  }

  /// Every field name the event carries, whether the build reached its phase or not.
  const PAGE_LOAD_PHASE_FIELDS: &[&str] = &[
    "spawn_queue_ms",
    "blocking_return_ms",
    "total_blocking_ms",
    "first_row_ms",
    "session_meta_ms",
    "live_state_ms",
    "bootstrap_inputs_ms",
    "bootstrap_memo_wait_ms",
    "bootstrap_memo_hit",
    "bootstrap_build_ms",
    "bootstrap_bytes",
    "sidebar_rows_ms",
    "corpus_memo_hit",
    "listing_corpus_memo_hit",
    "sequence_fields_ms",
    "sidebar_row_count",
    "sidebar_text_ms",
    "rows_memo_hit",
    "sidebar_inputs_ms",
    "sidebar_bytes",
    "render_globals_ms",
    "index_memo_wait_ms",
    "index_memo_hit",
    "index_build_ms",
    "template_render_ms",
    "page_body_memo_wait_ms",
    "page_body_hit",
    "page_body_build_ms",
    "substitution_ms",
    "compression_ms",
    "encoding",
    "identity_bytes",
    "compressed_bytes",
    "error",
  ];

  /// A chat-page build leaves one `page_load_phases` event per request: the spawn, data-read, memo, render and
  /// compression phases on a miss, the memo hits on a repeat, counts and bytes — and no session content, name,
  /// key or query string. The synthetic checkout keeps the first render inside the unit-test bound.
  #[tokio::test]
  async fn a_chat_page_build_leaves_a_page_load_phases_event() {
    let _page_state = PAGE_STATE.write().await;
    let recorded = charliebot_core::test_support::RecordedEvents::default();
    let _capture = charliebot_core::test_support::install_events(Arc::new(recorded.clone()));
    let home = tempfile::tempdir().expect("a temporary home");
    let repo = tempfile::tempdir().expect("a synthetic checkout");
    let web = repo.path().join("web");
    std::fs::create_dir_all(web.join("templates")).expect("the templates directory");
    // The template writes the two placeholders the body memo substitutes, padded past the compression minimum so
    // the event carries compressed bytes.
    std::fs::write(
      web.join("templates/index.html"),
      format!(
        "<script>const SESSION_BOOTSTRAP = {{{{ session_bootstrap_json|safe }}}};\nconst INITIAL_SESSIONS = {{{{ initial_sessions_json|safe }}}};\nconst LOAD_ERRORS = {{{{ load_errors|tojson }}}};</script>\n<!-- {} -->",
        "padding ".repeat(400),
      ),
    )
    .expect("the template");
    std::os::unix::fs::symlink(checkout_root().join("web/static"), web.join("static"))
      .expect("the static link");
    let (app, session_id) = gated_app_with_session_at(&home, repo.path()).await;

    let request = |path: &str| {
      Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::COOKIE, format!("{ACCESS_KEY_COOKIE}={TEST_ACCESS_KEY}"))
        .body(Body::empty())
        .expect("the request builds")
    };
    for path in [
      format!("/?session={session_id}"),
      format!("/?session={session_id}"),
      format!("/?session={session_id}"),
      format!("/?session={session_id}"),
      "/".to_string(),
    ] {
      let response = app.clone().oneshot(request(&path)).await.expect("the chat page answers");
      let status = response.status();
      let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
      assert_eq!(status, StatusCode::OK, "{path}: {}", String::from_utf8_lossy(&body));
    }

    let events = recorded.events();
    let phases: Vec<_> = events
      .iter()
      .filter(|event| {
        event.get("message").is_some_and(|message| message.contains("page_load_phases"))
      })
      .collect();
    assert_eq!(phases.len(), 5, "each build leaves one event: {events:?}");
    for event in &phases {
      for name in PAGE_LOAD_PHASE_FIELDS {
        assert!(event.contains_key(*name), "the event has no {name} field: {event:?}");
      }
    }

    // The first build: every phase ran, every memo missed, and the deflate is timed at its own site.
    let first = phases[0];
    for name in [
      "spawn_queue_ms",
      "blocking_return_ms",
      "total_blocking_ms",
      "session_meta_ms",
      "live_state_ms",
      "bootstrap_inputs_ms",
      "bootstrap_memo_wait_ms",
      "bootstrap_build_ms",
      "bootstrap_bytes",
      "sidebar_rows_ms",
      "corpus_memo_hit",
      "listing_corpus_memo_hit",
      "sequence_fields_ms",
      "sidebar_row_count",
      "sidebar_text_ms",
      "rows_memo_hit",
      "sidebar_inputs_ms",
      "sidebar_bytes",
      "render_globals_ms",
      "index_memo_wait_ms",
      "index_memo_hit",
      "index_build_ms",
      "template_render_ms",
      "page_body_memo_wait_ms",
      "page_body_hit",
      "page_body_build_ms",
      "substitution_ms",
      "compression_ms",
      "identity_bytes",
      "compressed_bytes",
    ] {
      let field = phase(first, name);
      assert!(is_set(field), "{name} is unset on the first build: {field}");
    }
    assert_eq!(phase(first, "first_row_ms"), "None", "a named session skips the lookup");
    assert_eq!(phase(first, "bootstrap_memo_hit"), "Some(false)");
    assert_eq!(phase(first, "corpus_memo_hit"), "Some(false)");
    assert_eq!(phase(first, "listing_corpus_memo_hit"), "Some(false)");
    assert_eq!(phase(first, "rows_memo_hit"), "Some(false)");
    assert_eq!(phase(first, "index_memo_hit"), "Some(false)");
    assert_eq!(phase(first, "page_body_hit"), "Some(false)");
    assert_eq!(phase(first, "encoding"), "Some(\"gzip\")");
    assert_eq!(phase(first, "error"), "None");
    assert_eq!(some_number(phase(first, "sidebar_row_count")), 1);
    assert!(
      some_number(phase(first, "compressed_bytes")) < some_number(phase(first, "identity_bytes")),
      "the gzip form is smaller than the identity body"
    );

    // Every event pays the queue and blocking timings, and a successful build carries no error.
    for event in &phases {
      for name in ["spawn_queue_ms", "blocking_return_ms", "total_blocking_ms"] {
        assert!(is_set(phase(event, name)), "{name} is unset: {event:?}");
      }
      assert_eq!(phase(event, "error"), "None", "{event:?}");
    }

    // The second build: the answer memo already hits while the corpus inputs are still settling.
    let second = phases[1];
    assert_eq!(phase(second, "bootstrap_memo_hit"), "Some(true)");
    assert_eq!(phase(second, "bootstrap_build_ms"), "None");
    assert_eq!(phase(second, "corpus_memo_hit"), "Some(false)");
    assert_eq!(phase(second, "listing_corpus_memo_hit"), "Some(false)");
    assert_eq!(phase(second, "rows_memo_hit"), "Some(true)");
    assert_eq!(phase(second, "index_memo_hit"), "Some(true)");
    assert_eq!(phase(second, "index_build_ms"), "None");
    assert_eq!(phase(second, "page_body_hit"), "None", "the answer memo served the whole build");
    assert_eq!(phase(second, "substitution_ms"), "None");
    assert_eq!(phase(second, "compression_ms"), "None", "no deflate ran on a memo hit");
    assert!(is_set(phase(second, "index_memo_wait_ms")), "the memo wait is still paid");

    // The settled repeat: every memo hits, so no build, substitution or deflate runs again.
    let third = phases[2];
    assert_eq!(phase(third, "corpus_memo_hit"), "Some(true)");
    assert_eq!(
      phase(third, "listing_corpus_memo_hit"),
      "None",
      "a corpus hit never consults the listing corpus"
    );
    assert_eq!(phase(third, "rows_memo_hit"), "Some(true)");
    assert_eq!(phase(third, "index_memo_hit"), "Some(true)");
    assert_eq!(phase(third, "index_build_ms"), "None");
    assert_eq!(phase(third, "page_body_hit"), "None");
    assert_eq!(phase(third, "compression_ms"), "None");

    // The root: the first-row lookup runs, the query differs so the answer memo misses,
    // and the page-body memo still serves the compressed form without a second deflate.
    let root = phases[4];
    assert!(is_set(phase(root, "first_row_ms")), "the unnamed request looks the row up");
    assert_eq!(phase(root, "corpus_memo_hit"), "Some(true)");
    assert_eq!(phase(root, "index_memo_hit"), "Some(false)");
    assert!(is_set(phase(root, "index_build_ms")), "the new query rebuilds the answer");
    assert!(is_set(phase(root, "template_render_ms")));
    assert_eq!(phase(root, "page_body_hit"), "Some(true)");
    assert_eq!(phase(root, "page_body_build_ms"), "None");
    assert_eq!(phase(root, "substitution_ms"), "None");
    assert_eq!(phase(root, "compression_ms"), "None", "the memo serves the compressed bytes");
    assert!(is_set(phase(root, "identity_bytes")));
    assert!(is_set(phase(root, "compressed_bytes")));

    // The event carries timings, counts, byte lengths, memo states and the encoding — never content.
    for event in &phases {
      for (name, value) in event.iter() {
        for secret in [
          session_id.as_str(),
          SYNTHETIC_SESSION_NAME,
          TEST_ACCESS_KEY,
          "session=",
          "charliebot-initial-sessions",
        ] {
          assert!(!value.contains(secret), "the {name} field carries {secret:?}: {event:?}");
        }
      }
    }
  }
}

#[cfg(test)]
#[path = "pages_sudo_badge_tests.rs"]
mod sudo_badge_tests;

#[cfg(test)]
#[path = "pages_home_card_tests.rs"]
mod home_card_tests;
