use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::slice::Iter;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use lru::LruCache;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use charliebot_cli_common::fields::LIMIT;
use charliebot_compat::compression::{
  HandlerNegotiated, ResponseEncoding, coded_entity_tag, coded_response, entity_tag,
  gzip_memoized_body, json_bytes_response,
};
use charliebot_compat::kept_form;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::routing::{get_only, post_only, refuse_other_methods};
use charliebot_compat::{extract, responses};
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_services::FeatureContext;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::metadata::{
  HAS_PENDING_TRIGGER, HAS_RUNNING_TASKS, HAS_UNREAD, NEXT_TRIGGER_AT, PENDING_TRIGGER_COUNT,
  RUN_BACKEND, SessionMetadata, TASK_STATE, THINKING_SINCE, UtcDateTime, WORK_STATE,
};
use charliebot_store::request_probe::Lap;
use charliebot_store::sidebar_state::{self, DerivedSidebarMap};
use charliebot_store::{ArchiveCursor, Store, StoreError, StoreResult};
use serde_json::{Map, Value, json};

use crate::api;
use crate::listing::{self, CompactListingMemo, ListingForm, SessionsListMemos};
use crate::route_support::{Query, blocking_store, store_error};
use crate::shell_config;
use crate::sidebar::SidebarFields;
use crate::slow_request::blocking_store_logged;
use crate::{Handles, SessionRouteState};
use crate::{search, sidebar, status_delta, tree, write_routes};

mod compressed;
mod find_search;
mod title_search;
mod title_state;

use compressed::{search_response, tree_response};

static ACTIVE_MEMOS: LazyLock<SessionsListMemos> = LazyLock::new(SessionsListMemos::default);
static COMPACT_LISTING_MEMO: LazyLock<CompactListingMemo> =
  LazyLock::new(CompactListingMemo::default);
static MOVE_LISTING_MEMO: LazyLock<CompactListingMemo> = LazyLock::new(CompactListingMemo::default);
const STATUS_BODY_MEMO_LIMIT: usize = 4;

type StatusBodyCache = Mutex<LruCache<StatusKey, Arc<StatusBody>>>;
static STATUS_BODY_MEMO: OnceLock<StatusBodyCache> = OnceLock::new();

/// The body length below which the transport middleware leaves a response uncompressed (`GZipMiddleware`).
const TRANSPORT_GZIP_MINIMUM_SIZE: usize = 1000;

/// The identity of one status body.
///
/// A `filter=all` body answers the Workspace's rows, and the listing's derived overlay names that corpus. The
/// overlay holds one entry per row, and a rebuild replaces it whenever a row, an overlay or the order moves. The key
/// holds that overlay instead of the 7,160 id strings, so a repeat poll neither clones nor sorts nor compares them. A
/// request's own ids key on [`IdSet`] under both filters: the list is shared while the `ids` string repeats, so its
/// poll neither clones nor compares the strings either. A filter that adds its members builds that union per request,
/// as [`StatusIds`] states. `generation` names the sidebar state the body reads beyond the rows, and `since` the
/// answer's own delta base. A page that holds the state of its last answer sends that answer's token back, so the
/// same state answers with the same token.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum StatusKey {
  Listing {
    derived: ListingOverlay,
    extra: IdSet,
    generation: u64,
    since: Option<String>,
    answer: StatusAnswer,
    newer_config: Option<String>,
  },
  Ids {
    filter: Option<String>,
    members: Vec<String>,
    ids: StatusIds,
    generation: u64,
    since: Option<String>,
    answer: StatusAnswer,
    newer_config: Option<String>,
  },
}

/// Which rows a status body carries.
///
/// `Set` answers every row of the filter's set. `Named` answers the ids the request names, while the filter still
/// names the set that membership follows. A page that paints its first screen asks for the rows it paints rather
/// than every row of the home.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum StatusAnswer {
  Set,
  Named,
}

/// The listing's derived overlay as a key part. It compares and hashes by address, and it holds the overlay so the
/// address stays this overlay's alone while the entry lives.
#[derive(Clone, Debug)]
struct ListingOverlay(Arc<DerivedSidebarMap>);

impl PartialEq for ListingOverlay {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.0, &other.0)
  }
}

impl Eq for ListingOverlay {}

impl Hash for ListingOverlay {
  fn hash<H: Hasher>(&self, state: &mut H) {
    Arc::as_ptr(&self.0).hash(state);
  }
}

/// The request's own ids, parsed, deduped and sorted once per distinct `ids` query string.
///
/// A page polls one row set every few seconds, and its URL names the ids in one canonical order, so the string
/// repeats while the view holds. Parsing it costs one allocation per id and one hash-set entry per id, and hashing
/// the key then hashes every id again. A repeat poll reads the list this memo kept instead.
///
/// The entries are found by comparing the request's own value, most recently served first, rather than by hashing
/// it. The value runs to a few kilobytes, and comparing those bytes reaches the entry sooner than hashing them does.
/// The cap is small, so a repeat poll meets its own entry first and a new value meets at most
/// [`NAMED_ID_SET_MEMO_LIMIT`].
static NAMED_ID_SETS: LazyLock<Mutex<Vec<NamedIdSet>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// One kept parse: the `ids` value a request sent, and the id list it parsed to.
type NamedIdSet = (String, Arc<Vec<String>>);

/// The cap on the `ids` strings the parse memo keeps, larger than the answer memo's because a page alternates a few
/// row sets and each keeps its own parse.
const NAMED_ID_SET_MEMO_LIMIT: usize = 8;

/// One request's ids as a key part. It compares and hashes by address, and it holds the list so the address stays
/// this list's alone while the entry lives.
#[derive(Clone, Debug)]
struct IdSet(Arc<Vec<String>>);

impl PartialEq for IdSet {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.0, &other.0)
  }
}

impl Eq for IdSet {}

impl Hash for IdSet {
  fn hash<H: Hasher>(&self, state: &mut H) {
    Arc::as_ptr(&self.0).hash(state);
  }
}

/// The row set one `Ids` answer carries, as a key part.
///
/// A request with no filter carries the ids it names, and the shared parse names those, so a repeat poll compares
/// one address. A filter adds its own members to the set, and a membership that moved must produce a different key:
/// that union is built here and compares by content.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum StatusIds {
  Named(IdSet),
  Union(Vec<String>),
}

impl StatusIds {
  fn as_slice(&self) -> &[String] {
    match self {
      Self::Named(ids) => ids.as_slice(),
      Self::Union(ids) => ids.as_slice(),
    }
  }

  fn to_vec(&self) -> Vec<String> {
    self.as_slice().to_vec()
  }

  fn is_empty(&self) -> bool {
    self.as_slice().is_empty()
  }
}

impl IdSet {
  /// The parsed id list a request's `ids` value names, read from [`NAMED_ID_SETS`] when the string repeats.
  fn of(raw: Option<&str>) -> Self {
    let Some(raw) = raw else { return Self::empty() };
    let mut memo = NAMED_ID_SETS.lock().expect("named id set memo mutex is not poisoned");
    if let Some(index) = memo.iter().position(|(kept, _)| kept == raw) {
      let (kept, ids) = memo.remove(index);
      memo.insert(0, (kept, Arc::clone(&ids)));
      return Self(ids);
    }
    let ids = Arc::new(sorted_unique(parse_session_ids(raw)));
    memo.insert(0, (raw.to_string(), Arc::clone(&ids)));
    memo.truncate(NAMED_ID_SET_MEMO_LIMIT);
    Self(ids)
  }

  /// An empty id list, shared so the keys of the requests that name no id are one key.
  fn empty() -> Self {
    static EMPTY: LazyLock<IdSet> = LazyLock::new(|| IdSet(Arc::new(Vec::new())));
    EMPTY.clone()
  }

  fn as_slice(&self) -> &[String] {
    self.0.as_slice()
  }

  /// The ids as an owned list, for the parts of an answer that keep or extend it.
  fn to_vec(&self) -> Vec<String> {
    self.0.as_ref().clone()
  }

  fn iter(&self) -> Iter<'_, String> {
    self.0.iter()
  }
}

/// One status body: the plain bytes, their entity tag, and on the first request that accepts gzip, their compressed
/// form.
///
/// A repeat request shares both allocations instead of copying the body. The tag is hashed once per body, when the body
/// is built, so a repeat gzip answer names its coded tag without hashing the body again. The memo keeps the body,
/// so its compressed form is paid once per version and takes the smaller of the level-9 and level-8 forms. On the
/// 14,451-row status body, `gzip_memoized_body` is 308,869 bytes against 322,108 bytes for zstd level 9 (+4.3%) while
/// zstd level 19 takes over 2 seconds per churn miss, so status responses keep gzip when a client accepts it.
struct StatusBody {
  plain: Bytes,
  tag: String,
  gzip: OnceLock<Bytes>,
}

impl StatusBody {
  fn new(plain: Bytes) -> Self {
    let tag = entity_tag(&plain);
    Self { plain, tag, gzip: OnceLock::new() }
  }

  /// The gzip form of the body, which `compress` makes once and runs with no memo lock held.
  fn gzip_bytes(&self, compress: impl FnOnce(&[u8]) -> Vec<u8>) -> Bytes {
    kept_form::serve_once(&self.gzip, || compress(&self.plain[..]))
  }
}

fn status_memo() -> &'static StatusBodyCache {
  STATUS_BODY_MEMO.get_or_init(|| {
    Mutex::new(LruCache::new(
      NonZeroUsize::new(STATUS_BODY_MEMO_LIMIT).expect("the status memo limit is nonzero"),
    ))
  })
}

fn get_status_body(key: &StatusKey) -> Option<Arc<StatusBody>> {
  let mut memo = status_memo().lock().expect("status body memo mutex is not poisoned");
  memo.get(key).cloned()
}

fn store_status_body(key: StatusKey, body: Arc<StatusBody>) {
  let mut memo = status_memo().lock().expect("status body memo mutex is not poisoned");
  memo.put(key, body);
}

/// The response for one status body, gzip-compressed when the request accepts gzip.
///
/// The status answer takes gzip alone, by the static assets' rule ([`ResponseEncoding::for_gzip_request`]), so it
/// carries [`HandlerNegotiated`]: a client that takes only zstd gets the identity body the parent served, not the zstd
/// form the transport would otherwise give it.
fn status_response(request: &Request<Body>, body: &StatusBody) -> Response {
  let coding = ResponseEncoding::for_gzip_request(request.headers()).compressed();
  let mut response = match coding {
    Some(coding) => {
      let tag = coded_entity_tag(&body.tag, coding);
      coded_response(APPLICATION_JSON, body.gzip_bytes(gzip_memoized_body), coding, &tag)
    }
    None => {
      // The identity answer is a choice Accept-Encoding made too, so a cache keys it on that header, as the coded
      // answer does.
      let mut response = json_bytes_response(body.plain.clone());
      response.headers_mut().insert(header::VARY, HeaderValue::from_static(ACCEPT_ENCODING));
      response
    }
  };
  response.extensions_mut().insert(HandlerNegotiated);
  response
}

/// The route patterns `routes` mounts, the merged writes, fork and detail routers included. The trailing-slash redirect
/// matches a path against them.
pub(crate) const ROUTE_PATTERNS: &[&str] = &[
  api::SESSIONS_PATH,
  api::SESSION_BACKEND_PATH,
  api::SESSIONS_ARCHIVED_PATH,
  api::SESSIONS_STARRED_PATH,
  api::SESSIONS_GROUPS_PATH,
  api::SESSIONS_STATUS_PATH,
  api::SESSION_TREE_PATH,
  api::SESSIONS_SEARCH_PATH,
  api::SESSIONS_GROUPS_RENAME_PATH,
  api::SESSIONS_GROUPS_DELETE_PATH,
  api::SESSION_READ_PATH,
  api::SESSION_STAR_PATH,
  api::SESSION_UNSTAR_PATH,
  api::SESSION_GROUP_PATH,
  api::SESSION_ROUND_RATE_PATH,
  api::SESSION_PERMANENT_PATH,
  api::SESSION_FORK_PATH,
  api::SESSION_ELONE_PATH,
  api::SESSION_PENDING_TRIGGERS_PATH,
  api::SESSION_BOOTSTRAP_PATH,
  api::SESSION_USAGE_PATH,
  api::SESSION_EVENTS_PATH,
  api::SESSION_TRANSCRIPT_PATH,
  api::SESSION_EVENTS_JSONL_PATH,
  api::SESSION_RUNS_PATH,
  api::SESSION_TASK_INPUTS_PENDING_PATH,
  api::SESSION_PATH,
];

/// Every supported listing route below `/api/sessions`.
pub(crate) fn routes(handles: &Arc<Handles>) -> Router {
  Router::new()
    .route(
      api::SESSIONS_PATH,
      refuse_other_methods(get(list_active).post(write_routes::create_session), "GET"),
    )
    .route(api::SESSION_BACKEND_PATH, post_only(write_routes::switch_backend))
    .route(api::SESSIONS_ARCHIVED_PATH, get_only(list_archived))
    .route(api::SESSIONS_STARRED_PATH, get_only(list_starred))
    .route(api::SESSIONS_GROUPS_PATH, get_only(list_groups))
    .route(api::SESSIONS_STATUS_PATH, get_only(session_status))
    .route(api::SESSION_TREE_PATH, get_only(session_tree))
    .route(api::SESSIONS_SEARCH_PATH, get_only(session_search))
    .merge(crate::writes::routes())
    .merge(crate::fork_routes::routes())
    .merge(crate::detail::routes())
    .route(
      api::SESSION_PATH,
      refuse_other_methods(
        get(crate::detail::session_detail).patch(write_routes::patch_session),
        "GET",
      ),
    )
    .with_state(SessionRouteState(Arc::clone(handles)))
}

async fn list_active(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let uri = request.uri().clone();
  // `ids` asks for a row refresh: the named rows that the Workspace lists, and the ids it no longer lists.
  let query = Query::new(&request);
  if let Some(raw_ids) = query.get("ids") {
    let ids = parse_session_ids(raw_ids);
    if ids.is_empty() {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": "ids must name at least one session"}),
      );
    }
    let response = blocking_store_logged(&uri, move || {
      let page = listing::active_page_rows_for(&features.store, &features.hooks, &ids)?;
      let text = listing::row_refresh_text(&features.store, &page, &ids)?;
      Ok(responses::fast_json_rendered(StatusCode::OK, text.into_bytes()))
    })
    .await;
    return response.unwrap_or_else(store_error);
  }
  // `compact=1` asks for the page's column form of the same rows, which the sidebar decodes with the page's own
  // expander. `compact=move` asks for the four columns the session-move picker reads. A request naming no form keeps
  // the row array, and one naming another form is refused rather than answered with a form it did not ask for.
  let compact = match query.get("compact") {
    None => None,
    Some("1") => Some(ListingForm::Sidebar),
    Some("move") => Some(ListingForm::Move),
    Some(other) => {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": format!("unknown compact form: {other}")}),
      );
    }
  };
  // `screen=1` asks the sidebar's column form for the rows it paints before the reader expands a group, with each
  // group's whole row count under `$screen`. Only that form carries the counts, so another form's request naming it
  // is refused rather than answered with a form the request did not ask for.
  let screen = match query.get("screen") {
    None => false,
    Some("1") if matches!(compact, Some(ListingForm::Sidebar)) => true,
    Some(other) => {
      let detail = if matches!(compact, Some(ListingForm::Sidebar)) {
        format!("unknown screen form: {other}")
      } else {
        "screen names the rows a group preview paints, which only compact=1 carries".to_string()
      };
      return responses::json(StatusCode::UNPROCESSABLE_ENTITY, &json!({"detail": detail}));
    }
  };
  // The open session the first screen keeps visible, whatever its rank in the list. A page names it so the reader's
  // own row stays painted after a filter switch.
  let active = query.get("active").map(str::to_string);
  let services = Arc::clone(&features);
  let response = blocking_store_logged(&uri, move || {
    // The sidebar corpus is already filtered to the rows the Workspace lists, and it is kept until the corpus, the
    // subtree roots or the overlays move.
    let page = listing::active_page_rows(&features.store, &features.hooks)?;
    Ok(match compact {
      Some(ListingForm::Sidebar) => COMPACT_LISTING_MEMO.response(
        &request,
        &features.store,
        &page,
        ListingForm::Sidebar,
        screen,
        active.as_deref(),
      ),
      Some(ListingForm::Move) => {
        MOVE_LISTING_MEMO.response(&request, &features.store, &page, ListingForm::Move, false, None)
      }
      None => listing::sessions_list_page_response(&request, &features.store, &page, &ACTIVE_MEMOS),
    })
  })
  .await;
  let response = response.unwrap_or_else(store_error);
  if !response.status().is_server_error() {
    services.services.list_served();
  }
  response
}

pub(crate) async fn list_archived(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let query = Query::new(&request);
  let group = query.get("group").map(str::to_string);
  let limit = match query.parse_int(LIMIT, Some(100), None, None) {
    Ok(limit) => limit.clamp(1, 500) as usize,
    Err(response) => return *response,
  };
  // The cursor is read here, at the request boundary: a cursor that does not parse answers 400 with its reason.
  let cursor = match ArchiveCursor::parse(query.get("before"), query.get("before_id")) {
    Ok(cursor) => cursor,
    Err(error) => return store_error(error),
  };
  match archived_page(features, group, limit, cursor).await {
    Ok(response) => response,
    Err(error) => store_error(error),
  }
}

async fn archived_page(
  features: Arc<FeatureContext>,
  group: Option<String>,
  limit: usize,
  cursor: Option<ArchiveCursor>,
) -> Result<Response, StoreError> {
  let store = Arc::clone(&features.store);
  let page =
    blocking_store(move || store.list_archived_page(group.as_deref(), limit, cursor.as_ref()))
      .await?;
  let rows = page.sessions;
  let context = features.store.archived_context_rows(&rows).await?;
  let tail = ArchivedPageTail {
    has_more: page.has_more,
    next_before: page.next_before,
    next_before_id: page.next_before_id,
    groups: page.groups,
  };
  blocking_store(move || archived_page_body(&features, rows, context, tail)).await
}

/// The cursor and group fields of an archived page, which its body copies unchanged.
struct ArchivedPageTail {
  has_more: bool,
  next_before: Option<String>,
  next_before_id: Option<String>,
  groups: Vec<(Option<String>, usize)>,
}

fn archived_page_body(
  features: &FeatureContext,
  mut rows: Vec<SessionMetadata>,
  context: Vec<SessionMetadata>,
  tail: ArchivedPageTail,
) -> Result<Response, StoreError> {
  let page_ids: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
  let mut merged: Vec<(bool, SessionMetadata)> = rows
    .drain(..)
    .map(|row| (false, row))
    .chain(context.into_iter().map(|row| (true, row)))
    .collect();
  merged.sort_by(|left, right| {
    right.1.updated_at.cmp(&left.1.updated_at).then_with(|| right.1.id.cmp(&left.1.id))
  });
  let ids: Vec<String> = merged.iter().map(|(_, row)| row.id.clone()).collect();
  let ids =
    charliebot_services::sequence::listing_session_ids(features.hooks.sequence_controllers(), &ids);
  let listing_fields = features.hooks.sequence_listing_fields(&ids, UtcDateTime::now());
  let page_rows: Vec<Arc<SessionMetadata>> = merged
    .iter()
    .filter(|(context_only, row)| !context_only && page_ids.contains(&row.id))
    .map(|(_, row)| Arc::new(row.clone()))
    .collect();
  let context_rows: Vec<Arc<SessionMetadata>> = merged
    .iter()
    .filter(|(context_only, _)| *context_only)
    .map(|(_, row)| Arc::new(row.clone()))
    .collect();
  let status = sidebar::resolve_sidebar_state(
    &features.store,
    &features.hooks,
    &page_rows,
    SidebarFields { running: true, trigger: true, plan: true, waiting: true },
    false,
  )?;
  // A context row paints no running or trigger indicator, but the reader's sidebar still reads its waiting flag.
  let context_status = sidebar::resolve_sidebar_state(
    &features.store,
    &features.hooks,
    &context_rows,
    SidebarFields { running: false, trigger: false, plan: false, waiting: true },
    false,
  )?;
  let mut session_values = Vec::with_capacity(merged.len());
  for (context_only, row) in merged {
    let mut value = listing::metadata_value(&features.store, &row)?;
    let object = value.as_object_mut().expect("session metadata serializes to an object");
    object.insert(
      THINKING_SINCE.to_string(),
      features.store.busy_since(&row.id).map_or(Value::Null, |value| json!(value.to_str())),
    );
    object.insert(
      RUN_BACKEND.to_string(),
      listing::run_backend(&features.store, &row)?.map_or(Value::Null, Value::String),
    );
    let (derived, fields) = if context_only {
      (
        &context_status,
        SidebarFields { running: false, trigger: false, plan: false, waiting: true },
      )
    } else {
      (&status, SidebarFields { running: true, trigger: true, plan: true, waiting: true })
    };
    apply_derived_fields(
      &mut value,
      &row,
      derived.get(&row.id).map(Arc::as_ref),
      &features.store,
      fields,
    );
    listing::apply_listing_fields(
      &mut value,
      listing_fields.get(&row.id).cloned().unwrap_or_default(),
    );
    if context_only {
      value
        .as_object_mut()
        .expect("metadata serializes to an object")
        .insert("context_only".to_string(), Value::Bool(true));
    }
    session_values.push(value);
  }
  let groups = tail
    .groups
    .into_iter()
    .map(|(group, total)| json!({"group": group, "total": total}))
    .collect::<Vec<Value>>();
  let body = json!({
    "sessions": session_values,
    (api::HAS_MORE_FIELD): tail.has_more,
    (api::NEXT_BEFORE_FIELD): tail.next_before,
    "next_before_id": tail.next_before_id,
    "groups": groups,
  });
  Ok(responses::fast_json(StatusCode::OK, &body))
}

async fn list_starred(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  blocking_store(move || Ok(starred_response(&features, &request)))
    .await
    .unwrap_or_else(store_error)
}

/// The starred view: every starred session, or with `ids`, only the named rows among them, as a row refresh.
fn starred_response(features: &FeatureContext, request: &Request<Body>) -> Response {
  let query = Query::new(request);
  let refresh = query.get("ids").map(parse_session_ids);
  if refresh.as_ref().is_some_and(Vec::is_empty) {
    return responses::json(
      StatusCode::UNPROCESSABLE_ENTITY,
      &json!({"detail": "ids must name at least one session"}),
    );
  }
  let listed = match features.store.list_sessions(None, Some(true), None) {
    Ok(listed) => listed,
    Err(error) => return store_error(error),
  };
  let derived = match sidebar::resolve_sidebar_state(
    &features.store,
    &features.hooks,
    &listed.rows,
    SidebarFields { running: true, trigger: true, plan: true, waiting: true },
    false,
  ) {
    Ok(derived) => derived,
    Err(error) => return store_error(error),
  };
  if let Some(ids) = refresh {
    let text = match listing::row_refresh_text_for(
      &features.store,
      &listed.rows,
      &derived,
      &listed.sequence_fields,
      &ids,
      listing::STARRED_PROJECTION,
    ) {
      Ok(text) => text,
      Err(error) => return store_error(error),
    };
    return responses::fast_json_rendered(StatusCode::OK, text.into_bytes());
  }
  let rows = match listing::listed_values(
    &features.store,
    &listed.rows,
    &derived,
    &listed.sequence_fields,
    listing::STARRED_PROJECTION,
  ) {
    Ok(rows) => rows,
    Err(error) => return store_error(error),
  };
  responses::fast_json(StatusCode::OK, &Value::Array(rows))
}

async fn list_groups(State(features): State<Arc<FeatureContext>>) -> Response {
  match blocking_store(move || list_group_names(&features)).await {
    Ok(groups) => responses::fast_json(StatusCode::OK, &json!(*groups)),
    Err(error) => store_error(error),
  }
}

/// The names the last call returned, beside the row corpus it read them from.
///
/// The store serves a repeat call from one memoized corpus, whose rows it hands out as shared `Arc`s. One corpus
/// holds one set of names, so a call over the corpus the last call read answers the list that call built. The entry
/// holds the rows, so the address it keys on belongs to that corpus alone, and a rebuilt corpus never matches it.
struct GroupNames {
  rows: Arc<Vec<Arc<SessionMetadata>>>,
  names: Arc<Vec<String>>,
}

static GROUP_NAMES: Mutex<Option<GroupNames>> = Mutex::new(None);

/// The sorted, distinct, nonempty group names of every stored session.
///
/// The names come from the memoized metadata corpus, whose rows the listing memo shares as `Arc`s. A call over the
/// corpus the last call read returns the list that call built, because the walk picks the same field out of the same
/// rows.
///
/// The walk reads the metadata of every session of the home, and the home keeps each session's metadata in its own
/// allocation. A repeat call therefore costs a pass over the whole home to answer the same names.
fn list_group_names(features: &FeatureContext) -> StoreResult<Arc<Vec<String>>> {
  let (rows, _) = features.store.load_session_metas_snapshot_versioned(None)?;
  if let Some(cached) = GROUP_NAMES.lock().expect("group names mutex is not poisoned").as_ref()
    && Arc::ptr_eq(&cached.rows, &rows)
  {
    return Ok(Arc::clone(&cached.names));
  }
  let mut groups: Vec<String> = rows
    .iter()
    .filter_map(|meta| meta.group.as_ref().filter(|group| !group.is_empty()).cloned())
    .collect();
  groups.sort();
  groups.dedup();
  let names = Arc::new(groups);
  *GROUP_NAMES.lock().expect("group names mutex is not poisoned") =
    Some(GroupNames { rows, names: Arc::clone(&names) });
  Ok(names)
}

async fn session_status(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  blocking_store(move || Ok(session_status_response(&features, &request)))
    .await
    .unwrap_or_else(store_error)
}

/// Drops the count reservation of a poll that returned before a register answered it.
///
/// The count must name the poll's register even when the route leaves early, so a later read on this blocking thread
/// cannot answer a poll it did not count. A register that took the reservation leaves nothing to drop.
struct PollReservation;

impl Drop for PollReservation {
  fn drop(&mut self) {
    sidebar_state::forget_poll_reservation();
  }
}

/// The sidebar's status poll: the rows of one filter, plus any further sessions the page names, answered as the rows
/// whose state moved since the page's last answer.
///
/// A `since` token names the state the page holds. Without one, or with a token this process did not publish, the
/// answer carries every row. `answer=ids` names the rows the request's `ids` carry and leaves the filter to name the
/// set membership follows. A page that paints its first screen therefore downloads the rows it paints. The answer is
/// `{"token": <state>, "rows": {<id>: <state>}, "gone": [<id>, ...]}`: the token to send back, the rows that moved,
/// and the ids that left the filter's set.
///
/// `config` names the config fingerprint the page holds (shell_config.rs). A page behind the server's also gets
/// `"config": {"fingerprint": <current>, "tables": <model tables>}`.
fn session_status_response(features: &FeatureContext, request: &Request<Body>) -> Response {
  let query = Query::new(request);
  let filter = query.get("filter");
  let raw_ids = query.get("ids");
  if filter.is_none() && raw_ids.is_none() {
    return *extract::missing_query("ids");
  }
  // The filter names the row set the page shows, and the ids add the sessions the list does not paint, such as the
  // open chat. A view the registry does not know is refused rather than answered with an empty set. The filter's own
  // set is kept apart: membership follows it alone, since two pages on one filter name different extra sessions.
  //
  // `all` is the Workspace's page, whose memoized derived overlay names the row corpus. Every other filter names its
  // own rows. The key holds that overlay instead of 7,160 ids, so a repeat poll leaves the ids unbuilt. The ids the
  // request itself names are parsed once per distinct `ids` string and shared from there.
  let extra = IdSet::of(raw_ids);
  let force = match query.parse_bool("force", false) {
    Ok(force) => force,
    Err(response) => return *response,
  };
  let answer = match query.get("answer") {
    None => StatusAnswer::Set,
    Some("ids") => StatusAnswer::Named,
    Some(other) => {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": format!("unknown answer: {other}")}),
      );
    }
  };
  let since = query.get("since").map(str::to_string);
  let newer = match shell_config::newer_than(features, query.get("config")) {
    Ok(newer) => newer,
    Err(error) => return responses::internal_error(responses::CONFIG_ERROR_CLASS, error),
  };
  let newer_config = newer.as_ref().map(|config| config.fingerprint.clone());
  // Read the generation before the rows, so a state change during this request leaves the body stamped with a
  // generation no later request serves.
  let generation = sidebar_state::derived_generation();
  let mut page = None;
  let key = match filter {
    Some("all") => match listing::page_corpus_rows(&features.store, &features.hooks, false) {
      Ok(corpus) => {
        let overlay = ListingOverlay(corpus.derived);
        page = Some((corpus.rows, overlay.clone()));
        StatusKey::Listing {
          derived: overlay,
          extra: extra.clone(),
          generation,
          since: since.clone(),
          answer,
          newer_config: newer_config.clone(),
        }
      }
      Err(error) => return store_error(error),
    },
    name => {
      let members = match name {
        None => Vec::new(),
        Some(name) => match listing::status_filter_ids(&features.store, &features.hooks, name) {
          Ok(Some(rows)) => rows,
          Ok(None) => {
            return responses::json(
              StatusCode::UNPROCESSABLE_ENTITY,
              &json!({"detail": format!("unknown filter: {name}")}),
            );
          }
          Err(error) => return store_error(error),
        },
      };
      // A request that names no filter answers its own ids, so the shared list is the row set itself. A filter that
      // adds its members changes the set, and that union is built here.
      let ids = if members.is_empty() {
        StatusIds::Named(extra.clone())
      } else {
        StatusIds::Union(sorted_unique(
          members.iter().cloned().chain(extra.iter().cloned()).collect(),
        ))
      };
      if name.is_none() && ids.is_empty() {
        return responses::json(
          StatusCode::UNPROCESSABLE_ENTITY,
          &json!({"detail": "ids must name at least one session"}),
        );
      }
      StatusKey::Ids {
        filter: name.map(str::to_string),
        members: sorted_unique(members),
        ids,
        generation,
        since: since.clone(),
        answer,
        newer_config,
      }
    }
  };
  // A body whose corpus, sidebar state and delta base still hold is the body a rebuild would render. A miss rebuilds
  // every row payload: about 50 ms for 7,160 rows, on a poll an open page sends every few seconds. A repeat request
  // reads the memo instead. The poll still counts toward the periodic self-heal sweep, which moves the generation and
  // so replaces the entry. The route registers the poll itself, so the corpus above registers nothing.
  let probe = !force && sidebar_state::poll_begins_probe();
  let _poll = PollReservation;
  if !force && let Some(body) = get_status_body(&key) {
    // The self-heal probe is the only reader of a poll's row set, and nine polls in ten begin no probe, so a poll
    // that begins none builds no rows. The rows a probe poll reads are the ones it read before: the answer's own
    // rows, or the page corpus a set answer already holds. The count above reserved this poll's turn, so the
    // `count_memoized_read` below answers the same poll instead of racing another one for the turn.
    let owned;
    let sessions: &[Arc<SessionMetadata>] = match &page {
      Some((rows, _)) if answer == StatusAnswer::Set => rows.as_slice(),
      None | Some(_) if probe => {
        let source = if answer == StatusAnswer::Named {
          extra.as_slice()
        } else {
          match &key {
            StatusKey::Ids { ids, .. } => ids.as_slice(),
            StatusKey::Listing { .. } => {
              unreachable!("a listing poll answers a named or a set answer")
            }
          }
        };
        match fresh_sessions(features, source) {
          Ok(sessions) => {
            owned = sessions;
            &owned
          }
          Err(error) => {
            sidebar_state::forget_poll_reservation();
            return store_error(error);
          }
        }
      }
      Some((rows, _)) => rows.as_slice(),
      None => &[],
    };
    if let Err(error) = sidebar::count_memoized_read(&features.store, &features.hooks, sessions) {
      return store_error(error);
    }
    return status_response(request, &body);
  }
  // A named answer carries the request's rows. The filter's set still rides for membership alone, so a row that
  // leaves the filter is reported gone. Any other answer carries the whole set.
  let (requested, members) = if answer == StatusAnswer::Named {
    let members = match &key {
      StatusKey::Listing { .. } => page
        .as_ref()
        .map(|(rows, _)| sorted_unique(rows.iter().map(|row| row.id.clone()).collect()))
        .expect("a listing poll keeps its page rows"),
      StatusKey::Ids { members, .. } => members.clone(),
    };
    (extra.to_vec(), members)
  } else {
    match &page {
      Some((rows, _)) => {
        let members = sorted_unique(rows.iter().map(|row| row.id.clone()).collect());
        let mut requested = members.clone();
        requested.extend(extra.iter().cloned());
        (sorted_unique(requested), members)
      }
      None => match &key {
        StatusKey::Ids { ids, members, .. } => (ids.to_vec(), members.clone()),
        StatusKey::Listing { .. } => unreachable!("a listing poll keeps its page rows"),
      },
    }
  };
  let sessions = match fresh_sessions(features, &requested) {
    Ok(sessions) => sessions,
    Err(error) => return store_error(error),
  };
  let ids: Vec<String> = sessions.iter().map(|meta| meta.id.clone()).collect();
  // A named answer did not read the filter's other rows, so it cannot drop a member whose read failed.
  let members: Vec<String> = if answer == StatusAnswer::Named {
    members
  } else {
    let present: HashSet<&str> = ids.iter().map(String::as_str).collect();
    members.into_iter().filter(|id| present.contains(id.as_str())).collect()
  };
  let derived = match sidebar::resolve_sidebar_state(
    &features.store,
    &features.hooks,
    &sessions,
    SidebarFields { running: true, trigger: true, plan: true, waiting: true },
    force,
  ) {
    Ok(derived) => derived,
    Err(error) => return store_error(error),
  };
  let payloads =
    sessions.iter().map(|meta| status_row_payload(features, meta, derived.get(&meta.id))).collect();
  let delta = status_delta::record(filter, &members, &ids, payloads, since.as_deref());
  let mut answer_body = json!({
    "token": delta.token,
    "rows": Value::Object(delta.rows),
    "gone": delta.gone,
  });
  if let Some(config) = newer {
    answer_body["config"] = json!({"fingerprint": config.fingerprint, "tables": config.tables});
  }
  let body =
    Arc::new(StatusBody::new(Bytes::from(charliebot_compat::json::fast_json_bytes(&answer_body))));
  if !force {
    store_status_body(key, Arc::clone(&body));
  }
  status_response(request, &body)
}

/// The ids in sorted order, each once.
fn sorted_unique(mut ids: Vec<String>) -> Vec<String> {
  ids.sort();
  ids.dedup();
  ids
}

/// One row of the status answer: the facts the sidebar paints beside a session's name.
fn status_row_payload(
  features: &FeatureContext,
  meta: &SessionMetadata,
  entry: Option<&Arc<Map<String, Value>>>,
) -> Value {
  let mut payload = Map::new();
  payload.insert(HAS_UNREAD.to_string(), Value::Bool(meta.has_unread));
  payload.insert(
    HAS_RUNNING_TASKS.to_string(),
    entry.and_then(|row| row.get(HAS_RUNNING_TASKS)).cloned().unwrap_or(Value::Bool(false)),
  );
  payload.insert(
    THINKING_SINCE.to_string(),
    features
      .store
      .busy_since(&meta.id)
      .map_or(Value::Null, |value| json!(value.to_isoformat_text())),
  );
  payload.insert(
    HAS_PENDING_TRIGGER.to_string(),
    entry.and_then(|row| row.get(HAS_PENDING_TRIGGER)).cloned().unwrap_or(Value::Bool(false)),
  );
  payload.insert(
    PENDING_TRIGGER_COUNT.to_string(),
    entry.and_then(|row| row.get(PENDING_TRIGGER_COUNT)).cloned().unwrap_or(Value::from(0)),
  );
  let next = entry.and_then(|row| row.get(NEXT_TRIGGER_AT)).cloned().unwrap_or(Value::Null);
  payload.insert(
    NEXT_TRIGGER_AT.to_string(),
    next.as_str().map_or(next.clone(), |value| {
      UtcDateTime::parse(value).map_or(next.clone(), |at| json!(at.to_isoformat_text()))
    }),
  );
  payload.insert(
    sidebar_state::HAS_PENDING_PLAN_APPROVAL.to_string(),
    entry
      .and_then(|row| row.get(sidebar_state::HAS_PENDING_PLAN_APPROVAL))
      .cloned()
      .unwrap_or(Value::Bool(false)),
  );
  payload.insert(
    sidebar_state::HAS_WAITING_ITEMS.to_string(),
    entry
      .and_then(|row| row.get(sidebar_state::HAS_WAITING_ITEMS))
      .cloned()
      .unwrap_or(Value::Bool(false)),
  );
  let marked = entry.and_then(|row| row.get(sidebar_state::KEEP_IMPROVING));
  sidebar::insert_keep_improving(&mut payload, marked == Some(&Value::Bool(true)));
  if let Some(work_state) = entry.and_then(|row| row.get(WORK_STATE)) {
    payload.insert(WORK_STATE.to_string(), work_state.clone());
  }
  Value::Object(payload)
}

async fn session_tree(
  State(SessionRouteState(handles)): State<SessionRouteState>,
  request: Request<Body>,
) -> Response {
  let query = Query::new(&request);
  let parent_id = query.get(api::SESSION_TREE_PARENT_ID_QUERY).filter(|value| !value.is_empty());
  let include_archived = match query.parse_bool(api::SESSION_TREE_INCLUDE_ARCHIVED_QUERY, false) {
    Ok(value) => value,
    Err(response) => return *response,
  };
  let limit = match query.parse_int(LIMIT, Some(100), Some(1), Some(500)) {
    Ok(value) => value as usize,
    Err(response) => return *response,
  };
  let parent_id = parent_id.map(str::to_string);
  let cursor = query.get(api::SESSION_TREE_CURSOR_QUERY).map(str::to_string);
  let page = blocking_store_logged(request.uri(), move || {
    let lap = Lap::start(|probe| &mut probe.held_run_reasons);
    let held = handles.tasks.adapter.held_run_reasons()?;
    drop(lap);
    tree::tree_page(
      &handles.features.store,
      &held,
      parent_id.as_deref(),
      include_archived,
      limit,
      cursor.as_deref(),
    )
  })
  .await;
  match page {
    Ok(body) => tree_page_response(&request, body),
    Err(error) => task_http_error(error),
  }
}

/// A task-tree page sent with the compressed body a repeat request already encoded.
///
/// A page holds its bytes across requests while the tree and its rows hold, and compressing it again on every repeat
/// costs most of this route's latency. The memo answers a repeat with the bytes it already compressed.
///
/// The middleware leaves a response that names its own `Content-Encoding` untouched, so this sender writes the
/// headers the middleware would write: `Vary: Accept-Encoding` with the compressed body, and the plain response for a
/// body below the middleware's minimum size.
fn tree_page_response(request: &Request<Body>, body: Vec<u8>) -> Response {
  if body.len() < TRANSPORT_GZIP_MINIMUM_SIZE {
    return responses::fast_json_rendered(StatusCode::OK, body);
  }
  tree_response(request, body)
}

async fn session_search(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let query = Query::new(&request);
  let q = query.get("q").unwrap_or_default().trim().to_string();
  // `find=true` is `session find`: its own compact answer, over the same matching.
  let find = query.get(api::SESSIONS_SEARCH_FIND_QUERY).is_some_and(|value| value == "true");
  // `phase=titles` answers the title rows alone, before the chat sweep the full answer waits for.
  match query.get(api::SESSIONS_SEARCH_PHASE_QUERY) {
    None if find => return find_search::find_search(&features, q, false).await,
    None => {}
    Some(api::SESSIONS_SEARCH_TITLES_PHASE) if find => {
      return find_search::find_search(&features, q, true).await;
    }
    Some(api::SESSIONS_SEARCH_TITLES_PHASE) => {
      return title_search::title_search(&features, request, q).await;
    }
    Some(phase) => {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": format!("unknown search phase {phase}")}),
      );
    }
  }
  // A full answer that names its title phase's state takes its title rows from that state, so the caches below, which
  // hold rows as they stood when rendered, do not answer it.
  let title_phase = match title_state::named_by(query.get("title_state")) {
    Ok(phase) => phase,
    Err(detail) => {
      return responses::json(StatusCode::UNPROCESSABLE_ENTITY, &json!({"detail": detail}));
    }
  };
  let echoed = title_phase.is_some();
  let phase = title_phase.unwrap_or_default();
  let store = Arc::clone(&features.store);
  let registry = Arc::clone(&features.hooks);
  // Read the generation before the rows, so a state change during this request leaves the body this request keeps
  // stamped with a generation no later request serves.
  let generation = sidebar_state::derived_generation();
  // The server drops this future when the caller's connection ends, which stops the search's reads.
  let run = search::SearchRun::sidebar();
  let _caller = run.caller_guard();
  // A repeat query whose listing memo and file check still hold answers on this thread. The corpus and the body
  // are in memory, and the checks that answer it read no file. A fresh query, or one whose check has lapsed, takes
  // the blocking path below, which reads the files the answer depends on.
  if !echoed
    && let Some(corpus) = features.store.cached_session_metas_snapshot()
    && let Some((rows, body)) = search::repeat_answer(&q, &corpus, generation)
  {
    // The body resolved its sidebar fields when it was rendered, but the read still counts. The periodic self-heal
    // sweep a memoized answer starts is what catches an edit made outside the server.
    if let Err(error) = sidebar::count_memoized_read(&features.store, &features.hooks, &rows) {
      return store_error(error);
    }
    return search_response(&request, (*body).clone());
  }
  let (answer, derived, sequence_fields) = match blocking_store(move || {
    let mut answer = search::search_sessions(&store, &q, &run)?;
    run.log_if_stopped();
    if run.has_stopped() {
      return Err(StoreError::new("the search's caller is gone"));
    }
    store.mark_archived_workers(&mut answer.rows)?;
    let derived =
      sidebar::search_answer_state(&store, &registry, &answer.rows, answer.title_count, &phase)?;
    let sequence_fields = store.sequence_listing_fields(&answer.rows)?;
    Ok((answer, derived, sequence_fields))
  })
  .await
  {
    Ok(result) => result,
    Err(error) => return store_error(error),
  };
  // A repeat query holds the rows and their file signatures. While the derived state still sits at the generation the
  // body was rendered under, that body is the body a rebuild would render.
  if !echoed
    && let Some(source) = &answer.source
    && let Some(body) = source.body(generation)
  {
    return search_response(&request, (*body).clone());
  }
  let body =
    match listing::search_columns_text(&features.store, &answer.rows, &derived, &sequence_fields) {
      Ok(text) => text.into_bytes(),
      Err(error) => return store_error(error),
    };
  if !echoed && let Some(source) = &answer.source {
    source.remember_body(generation, Arc::new(body.clone()));
  }
  search_response(&request, body)
}

fn apply_derived_fields(
  value: &mut Value,
  meta: &SessionMetadata,
  derived: Option<&Map<String, Value>>,
  store: &Store,
  fields: SidebarFields,
) {
  let SidebarFields {
    running: include_running,
    trigger: include_trigger,
    plan: include_plan,
    waiting: include_waiting,
  } = fields;
  let object = value.as_object_mut().expect("session metadata serializes to an object");
  if include_running {
    object.insert(
      HAS_RUNNING_TASKS.to_string(),
      derived.and_then(|row| row.get(HAS_RUNNING_TASKS)).cloned().unwrap_or(Value::Bool(false)),
    );
    if let Some(work_state) = derived.and_then(|row| row.get(WORK_STATE)) {
      object.insert(WORK_STATE.to_string(), work_state.clone());
    }
  }
  if include_trigger {
    object.insert(
      HAS_PENDING_TRIGGER.to_string(),
      derived.and_then(|row| row.get(HAS_PENDING_TRIGGER)).cloned().unwrap_or(Value::Bool(false)),
    );
    object.insert(
      PENDING_TRIGGER_COUNT.to_string(),
      derived.and_then(|row| row.get(PENDING_TRIGGER_COUNT)).cloned().unwrap_or(Value::from(0)),
    );
    object.insert(
      NEXT_TRIGGER_AT.to_string(),
      derived.and_then(|row| row.get(NEXT_TRIGGER_AT)).cloned().unwrap_or(Value::Null),
    );
  }
  if include_plan {
    object.insert(
      sidebar_state::HAS_PENDING_PLAN_APPROVAL.to_string(),
      derived
        .and_then(|row| row.get(sidebar_state::HAS_PENDING_PLAN_APPROVAL))
        .cloned()
        .unwrap_or(Value::Bool(false)),
    );
  }
  if include_waiting {
    object.insert(
      sidebar_state::HAS_WAITING_ITEMS.to_string(),
      derived
        .and_then(|row| row.get(sidebar_state::HAS_WAITING_ITEMS))
        .cloned()
        .unwrap_or(Value::Bool(false)),
    );
    let marked = derived.and_then(|row| row.get(sidebar_state::KEEP_IMPROVING));
    sidebar::insert_keep_improving(object, marked == Some(&Value::Bool(true)));
  }
  // The listener overlay rides every listing this function serves (the archived and starred views), the way the page
  // listing's own row writer carries it.
  if let Some(listener) = derived.and_then(|row| row.get(sidebar_state::LISTENER_FIELD)) {
    object.insert(sidebar_state::LISTENER_FIELD.to_string(), listener.clone());
  }
  if let Some(state) = derived.and_then(|row| row.get(TASK_STATE)) {
    object.insert(TASK_STATE.to_string(), state.clone());
  }
  object.insert(
    THINKING_SINCE.to_string(),
    store.busy_since(&meta.id).map_or(Value::Null, |value| json!(value.to_str())),
  );
}

fn fresh_sessions(
  features: &FeatureContext,
  ids: &[String],
) -> Result<Vec<Arc<SessionMetadata>>, StoreError> {
  let mut rows = Vec::new();
  for id in ids {
    if let Some(meta) = features.store.get_session_cached_or_read_sync(id)? {
      rows.push(meta);
    }
  }
  Ok(rows)
}

fn parse_session_ids(ids: &str) -> Vec<String> {
  api::parse_session_ids(ids)
}

#[cfg(test)]
mod tests;
