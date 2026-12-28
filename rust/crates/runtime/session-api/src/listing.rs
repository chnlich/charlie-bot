//! Session listing projections shared by sidebar routes.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::response::Response;
use charliebot_agents::model_pool::POOL_MEMBER_FIELD;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, coded_entity_tag, coded_response, entity_tag,
  gzip_memoized_body, json_bytes_response, zstd_dynamic_body,
};
use charliebot_compat::kept_form::{self, CachedEncoding, is_same_body};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::event_types::POOL;
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{
  HAS_PENDING_TRIGGER, HAS_RUNNING_TASKS, HAS_UNREAD, NATIVE_MODEL, NEXT_TRIGGER_AT,
  PENDING_TRIGGER_COUNT, SCHEDULE_ALLOW_FAILURE, SCHEDULE_CRON, SCHEDULE_ENABLED,
  SCHEDULE_NEXT_RUN, SCHEDULE_TASK, SCHEDULE_TIMEZONE, SessionMetadata, SessionStatus,
  TASK_PARENT_ID_FIELD, TASK_SCHEDULE_SLOTS, TASK_STATE, THINKING_SINCE, UPDATED_AT_FIELD,
  WORK_STATE,
};
use charliebot_store::request_probe::{self, Lap, timed};
use charliebot_store::sidebar_state::{HAS_PENDING_PLAN_APPROVAL, HAS_WAITING_ITEMS};
use charliebot_store::{SharedSubtreeRoots, Store, StoreResult};
use page_rows::{
  CHANNEL_PLATFORM, ID_FIELD, PageRowText, PageRows, PageRowsScope, RowInputs, RowSchema,
  SidebarProjection, apply_sidebar_fields, compact_page_fields, page_columns_text, page_json_text,
  row_inputs,
};
use serde_json::{Map, Value};

use crate::page_phases::PagePhases;
use crate::route_support::Query;
use crate::sidebar::{self, SidebarFields};

pub use crate::sidebar::DerivedSidebarMap;
pub use page_rows::{LISTING_PROJECTION, PageRowsMemo, apply_listing_fields};
pub(crate) use page_rows::{metadata_value, run_backend};

mod page_rows;
pub mod prewarm;

#[derive(Default)]
struct SessionsListMemoState {
  whole_body: Option<WholeListingBody>,
  #[cfg(test)]
  render_calls: usize,
}

/// One rendered listing body, its corpus, its inputs, and the kept compressed form a request asked for.
///
/// The compressed form lives beside the body it encoded. A request that matches the inputs serves both without hashing
/// or comparing the body, which the memo would otherwise do to find the compressed bytes it already holds. Both are
/// `Bytes` handles, so a served response shares the stored buffer through a refcount bump.
struct WholeListingBody {
  source: ListingSource,
  inputs: Vec<RowInputs>,
  body: Bytes,
  /// The identity body's entity tag, hashed once when the body is rendered.
  tag: String,
  compressed: Option<CachedEncoding>,
}

/// The corpus one listing body rendered from, compared before the per-row inputs are rebuilt.
///
/// The rows compare by pointer. The store hands out one shared, immutable row while its content holds, so another
/// pointer means other content while the same pointer means an equal row. The derived overlays compare by pointer
/// too. Their builder keeps one map until a sidebar input moves, and every move bumps the generation that keys the
/// map, so the same map means the same overlays. The controllers build a fresh field map per request, so their
/// fields compare by value. Every other input a row reads from the store (busy state, run backend) moves through a
/// sidebar dirty mark, which also rebuilds the derived map.
struct ListingSource {
  /// The corpus when the caller handed out the listing memo's own allocation, compared by pointer.
  shared: Option<Arc<Vec<Arc<SessionMetadata>>>>,
  rows: Vec<Arc<SessionMetadata>>,
  derived: Arc<DerivedSidebarMap>,
  sequence_fields: HashMap<String, Map<String, Value>>,
}

impl ListingSource {
  fn of(
    rows: &[Arc<SessionMetadata>],
    shared: Option<&Arc<Vec<Arc<SessionMetadata>>>>,
    derived: &Arc<DerivedSidebarMap>,
    sequence_fields: &HashMap<String, Map<String, Value>>,
  ) -> Self {
    Self {
      shared: shared.cloned(),
      rows: rows.to_vec(),
      derived: Arc::clone(derived),
      sequence_fields: sequence_fields.clone(),
    }
  }

  fn holds(
    &mut self,
    rows: &[Arc<SessionMetadata>],
    shared: Option<&Arc<Vec<Arc<SessionMetadata>>>>,
    derived: &Arc<DerivedSidebarMap>,
    sequence_fields: &HashMap<String, Map<String, Value>>,
  ) -> bool {
    // The listing route hands out the memoized corpus itself, so one pointer comparison proves the same rows in the
    // same order instead of walking all of them. A route that filters the corpus into its own list passes no shared
    // allocation and keeps the row-by-row comparison. A rebuilt corpus that holds equal rows in a new allocation
    // still matches, and the source takes that allocation so the next request pays one comparison.
    let rows_hold = match (self.shared.as_ref(), shared) {
      (Some(before), Some(now)) if Arc::ptr_eq(before, now) => true,
      (Some(_), Some(_)) | (None, _) | (_, None) => {
        let equal = self.rows.len() == rows.len()
          && self.rows.iter().zip(rows.iter()).all(|(before, now)| Arc::ptr_eq(before, now));
        if equal {
          self.shared = shared.cloned();
          self.rows = rows.to_vec();
        }
        equal
      }
    };
    rows_hold && Arc::ptr_eq(&self.derived, derived) && self.sequence_fields == *sequence_fields
  }
}

/// The render and gzip memos owned by one sidebar listing route.
#[derive(Default)]
pub struct SessionsListMemos {
  state: Mutex<SessionsListMemoState>,
}

/// The active corpus a sidebar listing renders from: its rows, their derived overlays, and the controllers' row fields.
pub struct ListingCorpus {
  /// Active, unscheduled sessions, newest first.
  pub rows: Vec<Arc<SessionMetadata>>,
  /// The derived overlay of each row, keyed by session id.
  pub derived: Arc<DerivedSidebarMap>,
  /// The controllers' listing fields of each row, keyed by session id.
  pub sequence_fields: HashMap<String, Map<String, Value>>,
}

/// The active listing corpus one request built, reused while every input that shapes it still holds.
///
/// Building the corpus walks every active session: the store filters the corpus and asks each sequence controller
/// which rows it owns, and the sidebar resolves each row's overlay. A repeat listing reads the same corpus, so the
/// memo answers it from the identities that would move if any of it changed. The listing generation numbers the
/// metadata corpus, the derived archive ids name the archive filter, and the sidebar generation names the overlays.
/// Both identities are held weakly: a dropped store's corpus never answers another store's request.
static ACTIVE_CORPUS_MEMO: LazyLock<Mutex<Option<ActiveCorpusEntry>>> =
  LazyLock::new(|| Mutex::new(None));

/// One memo entry. The memo holds it by value. Only the store and registry it names are weak.
struct ActiveCorpusEntry {
  store: Weak<Store>,
  registry: Weak<RuntimeHooks>,
  generation: u64,
  archived: Arc<Vec<String>>,
  sidebar_generation: u64,
  rows: Arc<Vec<Arc<SessionMetadata>>>,
  derived: Arc<DerivedSidebarMap>,
}

impl ActiveCorpusEntry {
  /// Whether this entry was built from the corpus and overlays that `store` and `registry` hold now.
  fn holds(
    &self,
    store: &Arc<Store>,
    registry: &Arc<RuntimeHooks>,
    generation: u64,
    archived: &Arc<Vec<String>>,
    sidebar_generation: u64,
  ) -> bool {
    // An upgrade proves the named store still lives: a dropped store's address may be reused by the next store, and
    // its entry must never answer that one.
    self.store.upgrade().is_some_and(|held| Arc::ptr_eq(&held, store))
      && self.registry.upgrade().is_some_and(|held| Arc::ptr_eq(&held, registry))
      && self.generation == generation
      // The same index answers the common request, so the shared list's pointer is the whole comparison. A rebuilt
      // index holds an equal list in a new allocation, and the value comparison keeps the corpus it answered for.
      && (Arc::ptr_eq(&self.archived, archived) || self.archived.as_slice() == archived.as_slice())
      && self.sidebar_generation == sidebar_generation
  }
}

/// The active, non-scheduled sessions with their sidebar overlays and controller row fields.
pub fn active_listing_corpus(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
) -> StoreResult<ListingCorpus> {
  active_listing_corpus_timed(store, registry, None)
}

/// [`active_listing_corpus`] recording the corpus memo state into `phases`.
pub fn active_listing_corpus_timed(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<ListingCorpus> {
  let (_, generation) = timed(
    |p| &mut p.metas_snapshot,
    || store.load_session_metas_snapshot_versioned(Some(SessionStatus::Active)),
  )?;
  let archived = timed(|p| &mut p.archived_ids, || store.derived_archived_ids())?;
  let sidebar_generation = charliebot_store::sidebar_state::derived_generation();
  let cached = {
    let memo = timed(|p| &mut p.memo_lock_wait, || ACTIVE_CORPUS_MEMO.lock())
      .expect("the active corpus memo mutex is not poisoned");
    memo
      .as_ref()
      .filter(|entry| entry.holds(store, registry, generation, &archived, sidebar_generation))
      .map(|entry| (Arc::clone(&entry.rows), Arc::clone(&entry.derived)))
  };
  if let Some((rows, derived)) = cached {
    PagePhases::note(phases.as_deref_mut(), |p| p.listing_corpus_memo_hit = Some(true));
    // A memo hit still polls, because the periodic self-heal sweep is what catches an edit from outside the server.
    sidebar::count_memoized_read(store, registry, &rows)?;
    // The controllers' fields follow their own bindings, which move without the metadata corpus, so a repeat read
    // rebuilds them and serves only the rows and overlays from the memo.
    let sequence_fields =
      timed(|p| &mut p.sequence_fields, || store.sequence_listing_fields(&rows))?;
    return Ok(ListingCorpus { rows: rows.as_ref().clone(), derived, sequence_fields });
  }
  PagePhases::note(phases, |p| p.listing_corpus_memo_hit = Some(false));
  // `list_sessions` in its two steps, so each has its own time.
  let listed_rows = timed(
    |p| &mut p.row_list,
    || store.list_session_rows(Some(SessionStatus::Active), None, Some(false)),
  )?;
  let sequence_fields =
    timed(|p| &mut p.sequence_fields, || store.sequence_listing_fields(&listed_rows))?;
  let derived = sidebar::resolve_sidebar_state(
    store,
    registry,
    &listed_rows,
    SidebarFields { running: true, trigger: true, plan: true, waiting: true },
    false,
  )?;
  // Resolving the overlays probes the sessions that moved, and one probe bumps the sidebar generation, so the build
  // itself can move an input. A build that moved one stores nothing: its overlays were read under the older
  // generation, and the next request rebuilds them under the newer one and stores them.
  if charliebot_store::sidebar_state::derived_generation() == sidebar_generation {
    *timed(|p| &mut p.memo_lock_wait, || ACTIVE_CORPUS_MEMO.lock())
      .expect("the active corpus memo mutex is not poisoned") = Some(ActiveCorpusEntry {
      store: Arc::downgrade(store),
      registry: Arc::downgrade(registry),
      generation,
      archived,
      sidebar_generation,
      rows: Arc::new(listed_rows.clone()),
      derived: Arc::clone(&derived),
    });
  }
  Ok(ListingCorpus { rows: listed_rows, derived, sequence_fields })
}

/// The page corpus one request built, reused while every input that shapes it still holds.
///
/// Building the corpus walks every active session: the store filters the corpus, the sidebar resolves each row's
/// overlay, and the page keeps waiting paths within sidebar views. A repeat page request reads the same corpus, so
/// the memo answers it from the identities that would move if any of it changed. The listing generation names the
/// metadata corpus: the store numbers every rebuild, so the same number is the same rows in the same order. The
/// derived archive ids and the subtree roots name the two filters, and the sidebar generation names the overlays.
/// The repository identities name the store and registry the corpus came from. Both are held weakly: a dropped
/// store's corpus never answers another store's request.
static PAGE_CORPUS_MEMO: LazyLock<Mutex<Option<PageCorpusEntry>>> =
  LazyLock::new(|| Mutex::new(None));

/// One memo entry. The memo holds it by value. Only the store and registry it names are weak.
struct PageCorpusEntry {
  store: Weak<Store>,
  registry: Weak<RuntimeHooks>,
  generation: u64,
  archived: Arc<Vec<String>>,
  sequence_roots: Arc<HashMap<String, String>>,
  view_roots: Arc<HashMap<String, HashMap<String, String>>>,
  sidebar_generation: u64,
  rows: Arc<Vec<Arc<SessionMetadata>>>,
  index: Arc<HashMap<String, u32>>,
  derived: Arc<DerivedSidebarMap>,
}

impl PageCorpusEntry {
  /// Whether this entry was built from the corpus and overlays that `store` and `registry` hold now.
  fn holds(
    &self,
    store: &Arc<Store>,
    registry: &Arc<RuntimeHooks>,
    generation: u64,
    archived: &Arc<Vec<String>>,
    roots: &SharedSubtreeRoots,
    sidebar_generation: u64,
  ) -> bool {
    Weak::ptr_eq(&self.store, &Arc::downgrade(store))
      && Weak::ptr_eq(&self.registry, &Arc::downgrade(registry))
      && self.generation == generation
      // The same index answers the common request, so the shared list's pointer is the whole comparison. A rebuilt
      // index holds an equal list in a new allocation, and the value comparison keeps the corpus it answered for.
      && (Arc::ptr_eq(&self.archived, archived) || self.archived.as_slice() == archived.as_slice())
      && Arc::ptr_eq(&self.sequence_roots, &roots.sequence)
      && Arc::ptr_eq(&self.view_roots, &roots.views)
      && self.sidebar_generation == sidebar_generation
  }
}

/// Run `held` while this thread holds the page-corpus memo's lock.
#[cfg(test)]
pub(crate) fn with_page_corpus_memo_locked_for_test(held: impl FnOnce()) {
  let _memo = PAGE_CORPUS_MEMO.lock().expect("the page corpus memo mutex is not poisoned");
  held();
}

/// The sidebar corpus read without rendering a row. A memo hit still polls the sidebar state, because the periodic
/// self-heal sweep is what catches an edit from outside the server.
pub fn active_page_rows(store: &Arc<Store>, registry: &Arc<RuntimeHooks>) -> StoreResult<PageRows> {
  active_page_rows_timed(store, registry, None)
}

/// [`active_page_rows`] recording the corpus memo state, the controller-fields lap and the sidebar row count into
/// `phases`.
pub fn active_page_rows_timed(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<PageRows> {
  // Only the page route carries phases, and no record is armed there, so it arms its own. A caller without phases
  // may hold the slow-request line's record, which a nested `collect` would disarm.
  let corpus = match phases.as_deref_mut() {
    Some(page) => {
      let (corpus, probe) =
        request_probe::collect(|| page_corpus(store, registry, true, Some(&mut *page)));
      page.note_sidebar_probe(probe);
      corpus
    }
    None => page_corpus(store, registry, true, None),
  }?;
  PagePhases::note(phases.as_deref_mut(), |p| p.sidebar_row_count = Some(corpus.rows.len() as u64));
  let sequence_started = Instant::now();
  let sequence_fields =
    timed(|p| &mut p.sequence_fields, || store.sequence_listing_fields(&corpus.rows));
  PagePhases::record_lap(phases, sequence_started, |p| &mut p.sequence_fields_ms);
  let sequence_fields = sequence_fields?;
  Ok(PageRows { rows: corpus.rows, index: corpus.index, derived: corpus.derived, sequence_fields })
}

/// The Workspace page's row corpus and the derived overlay that names it, without the sequence controllers' row fields.
///
/// The status poll reads only the row ids and the overlay, and the overlay is the corpus' identity. A rebuild
/// replaces the overlay whenever a row, an overlay or the order moves. Asking for the rendered page's controller
/// fields here would sort and clone every id on each poll, so this route reads the corpus alone.
pub struct PageCorpusRows {
  pub rows: Arc<Vec<Arc<SessionMetadata>>>,
  pub derived: Arc<DerivedSidebarMap>,
}

/// The Workspace page's rows and overlay for a caller that registers its own poll.
///
/// `register` is false when the caller counts the poll itself: the corpus then reads the memo without counting the
/// same poll a second time.
pub fn page_corpus_rows(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  register: bool,
) -> StoreResult<PageCorpusRows> {
  let corpus = page_corpus(store, registry, register, None)?;
  Ok(PageCorpusRows { rows: corpus.rows, derived: corpus.derived })
}

/// The sidebar corpus with the sequence controller fields of `ids` alone. A row refresh reads this: it merges the
/// rows it names, so the corpus' other rows need no controller fields.
pub fn active_page_rows_for(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  ids: &[String],
) -> StoreResult<PageRows> {
  let corpus = page_corpus(store, registry, true, None)?;
  let sequence_fields =
    timed(|p| &mut p.sequence_fields, || store.sequence_listing_fields_for(ids))?;
  Ok(PageRows { rows: corpus.rows, index: corpus.index, derived: corpus.derived, sequence_fields })
}

/// The page corpus' rows, their id index, and the overlays.
struct PageCorpus {
  rows: Arc<Vec<Arc<SessionMetadata>>>,
  index: Arc<HashMap<String, u32>>,
  derived: Arc<DerivedSidebarMap>,
}

/// The id index of a page's rows.
fn page_row_index(rows: &[Arc<SessionMetadata>]) -> Arc<HashMap<String, u32>> {
  Arc::new(rows.iter().enumerate().map(|(index, row)| (row.id.clone(), index as u32)).collect())
}

/// The sidebar corpus, from the memo while every input that shapes it still holds.
///
/// A memo hit registers the poll unless `register` is false, because the periodic self-heal sweep is what catches an
/// edit from outside the server. A caller that registers the poll itself passes false, so one poll counts once.
fn page_corpus(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  register: bool,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<PageCorpus> {
  let (_, generation) = timed(
    |p| &mut p.metas_snapshot,
    || store.load_session_metas_snapshot_versioned(Some(SessionStatus::Active)),
  )?;
  let archived = timed(|p| &mut p.archived_ids, || store.derived_archived_ids())?;
  let roots = timed(|p| &mut p.subtree_roots, || store.subtree_roots_shared())?;
  let sidebar_generation = charliebot_store::sidebar_state::derived_generation();
  let cached = {
    let memo = timed(|p| &mut p.memo_lock_wait, || PAGE_CORPUS_MEMO.lock())
      .expect("the page corpus memo mutex is not poisoned");
    memo
      .as_ref()
      .filter(|entry| {
        entry.holds(store, registry, generation, &archived, &roots, sidebar_generation)
      })
      .map(|entry| (Arc::clone(&entry.rows), Arc::clone(&entry.index), Arc::clone(&entry.derived)))
  };
  request_probe::note(|probe| probe.corpus_memo_hit = Some(cached.is_some()));
  if let Some((rows, index, derived)) = cached {
    PagePhases::note(phases.as_deref_mut(), |p| p.corpus_memo_hit = Some(true));
    if register {
      sidebar::count_memoized_read(store, registry, &rows)?;
    }
    return Ok(PageCorpus { rows, index, derived });
  }
  PagePhases::note(phases.as_deref_mut(), |p| p.corpus_memo_hit = Some(false));
  let ListingCorpus { mut rows, derived, .. } =
    active_listing_corpus_timed(store, registry, phases)?;
  let filtering = Lap::start(|p| &mut p.row_list);
  retain_workspace_rows(&mut rows, &roots, &derived);
  let rows = Arc::new(rows);
  let index = page_row_index(&rows);
  drop(filtering);
  // Resolving the overlays probes the sessions that moved, and one probe bumps the sidebar generation, so the build
  // itself can move an input. A build that moved one stores nothing: its overlays were read under the older
  // generation, and the next request rebuilds them under the newer one and stores them.
  if charliebot_store::sidebar_state::derived_generation() == sidebar_generation {
    *timed(|p| &mut p.memo_lock_wait, || PAGE_CORPUS_MEMO.lock())
      .expect("the page corpus memo mutex is not poisoned") = Some(PageCorpusEntry {
      store: Arc::downgrade(store),
      registry: Arc::downgrade(registry),
      generation,
      archived,
      sequence_roots: roots.sequence,
      view_roots: roots.views,
      sidebar_generation,
      rows: Arc::clone(&rows),
      index: Arc::clone(&index),
      derived: Arc::clone(&derived),
    });
  }
  Ok(PageCorpus { rows, index, derived })
}

/// The row ids a status poll names by filter, or `None` when the sidebar has no filter of that name.
///
/// `all` is the Workspace's page. `starred` is every starred session, archived ones included. Any other name is a
/// sidebar view the registry knows, answered with the active rows that belong to it.
pub fn status_filter_ids(
  store: &Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  filter: &str,
) -> StoreResult<Option<Vec<String>>> {
  let ids = match filter {
    "all" => active_page_rows(store, registry)?.rows().iter().map(|row| row.id.clone()).collect(),
    "starred" => {
      store.list_sessions(None, Some(true), None)?.rows.iter().map(|row| row.id.clone()).collect()
    }
    view => {
      let views = store.view_subtree_roots()?;
      let Some(members) = views.get(view) else { return Ok(None) };
      active_listing_corpus(store, registry)?
        .rows
        .iter()
        .filter(|row| members.contains_key(&row.id))
        .map(|row| row.id.clone())
        .collect()
    }
  };
  Ok(Some(ids))
}

/// The id of the row that a page opened without a session shows.
///
/// The lookup reads only the row order, so it skips the derived overlays and the controller row fields that the
/// rendered page needs.
pub fn first_page_row_id(store: &Arc<Store>) -> StoreResult<Option<String>> {
  let rows = store.list_session_rows(Some(SessionStatus::Active), None, Some(false))?;
  let roots = store.subtree_roots_shared()?;
  Ok(rows.iter().find(|row| outside_owned_subtrees(row, &roots)).map(|row| row.id.clone()))
}

/// Keep the path to each waiting row in a sidebar view. A shared ancestor needs only one walk.
fn retain_workspace_rows(
  rows: &mut Vec<Arc<SessionMetadata>>,
  roots: &SharedSubtreeRoots,
  derived: &DerivedSidebarMap,
) {
  rows.retain(|row| !roots.sequence.contains_key(&row.id));
  let parents: HashMap<_, _> = rows
    .iter()
    .filter(|row| roots.views.values().any(|members| members.contains_key(&row.id)))
    .map(|row| (row.id.as_str(), row.task_parent_id.as_deref()))
    .collect();
  let mut keep = HashSet::new();
  for &id in parents.keys() {
    if derived.get(id).and_then(|fields| fields.get(HAS_WAITING_ITEMS)) != Some(&Value::Bool(true))
    {
      continue;
    }
    let mut current = Some(id);
    while let Some(id) = current
      && keep.insert(id.to_owned())
    {
      current = parents.get(id).copied().flatten();
    }
  }
  rows.retain(|row| outside_owned_subtrees(row, roots) || keep.contains(&row.id));
}

/// Whether a row stands outside every sequence subtree and every view subtree.
fn outside_owned_subtrees(row: &SessionMetadata, roots: &SharedSubtreeRoots) -> bool {
  !roots.sequence.contains_key(&row.id)
    && !roots.views.values().any(|members| members.contains_key(&row.id))
}

/// The chat page's row projection: running, trigger and waiting state, the run backend, and no plan badge.
const PAGE_PROJECTION: SidebarProjection = SidebarProjection {
  include_running: true,
  include_trigger: true,
  include_plan: false,
  include_waiting: true,
  display_backend: true,
  include_run_backend: true,
};

/// The starred view's row projection: its route renders the run backend and no plan badge.
pub const STARRED_PROJECTION: SidebarProjection = SidebarProjection {
  include_running: true,
  include_trigger: true,
  include_plan: false,
  include_waiting: true,
  display_backend: false,
  include_run_backend: true,
};

/// The chat page's sidebar rows as their column text.
///
/// `clear_unread` names the active session. Its row renders with `has_unread` false and is left out of the memo, so
/// a later request that names another active session does not serve the marked row.
///
/// `active` names the session the page shows. The text carries the rows the sidebar paints before the reader expands
/// a group ([`PageFirstScreen`]), and `active`'s row and subtree are always among them.
pub fn active_page_json_text(
  store: &Store,
  page: &PageRows,
  clear_unread: Option<&str>,
  active: Option<&str>,
  memo: &PageRowsMemo,
) -> StoreResult<Arc<String>> {
  active_page_json_text_timed(store, page, clear_unread, active, memo, None)
}

/// [`active_page_json_text`] recording the rows memo state and the row-inputs lap into `phases`.
pub fn active_page_json_text_timed(
  store: &Store,
  page: &PageRows,
  clear_unread: Option<&str>,
  active: Option<&str>,
  memo: &PageRowsMemo,
  phases: Option<&mut PagePhases>,
) -> StoreResult<Arc<String>> {
  page_json_text(
    store,
    page,
    clear_unread,
    PageRowsScope::FirstScreen { active },
    memo,
    PAGE_PROJECTION,
    RowSchema::Page,
    phases,
  )
}

/// A page's sidebar rows with their controller fields and route-local body and gzip memos.
///
/// The page hands out the corpus as the listing memo's own allocation, so its row and overlay identities are the
/// memo's. A repeat request proves the corpus unchanged with one pointer comparison.
pub fn sessions_list_page_response(
  request: &Request<Body>,
  store: &Store,
  page: &PageRows,
  memos: &SessionsListMemos,
) -> Response {
  sessions_list_response(
    request,
    store,
    page.rows(),
    Some(&page.rows),
    page.derived(),
    page.sequence_fields(),
    memos,
  )
}

/// The sidebar rows with their controller fields and route-local body and gzip memos.
///
/// `shared` names the allocation a memoized corpus was handed out as, when the caller holds one. A route that filters
/// the corpus into a list of its own passes `None` and the source compares row by row.
pub fn sessions_list_response(
  request: &Request<Body>,
  store: &Store,
  rows: &[Arc<SessionMetadata>],
  shared: Option<&Arc<Vec<Arc<SessionMetadata>>>>,
  derived: &Arc<DerivedSidebarMap>,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  memos: &SessionsListMemos,
) -> Response {
  let projection = LISTING_PROJECTION;
  let encoding = ResponseEncoding::for_request(request.headers());
  let mut state = timed(|p| &mut p.memo_lock_wait, || memos.state.lock())
    .expect("sessions list memo mutex is not poisoned");
  let rendering = Lap::start(|p| &mut p.row_render);
  // The corpus check answers the common request before it walks every row's inputs. It proves every input the body
  // reads still holds, so the body it returns is the body a rebuild would render.
  let source_holds = state
    .whole_body
    .as_mut()
    .is_some_and(|whole| whole.source.holds(rows, shared, derived, sequence_fields));
  if source_holds {
    request_probe::note(|probe| probe.listing_body_memo_hit = Some(true));
  } else {
    let inputs = match row_inputs(store, rows, derived, sequence_fields, projection) {
      Ok(inputs) => inputs,
      Err(error) => {
        return charliebot_compat::responses::internal_error("RuntimeError", error.to_string());
      }
    };
    // As `_sessions_list_response`: an unchanged corpus with unchanged overlays serves the rendered body again and
    // renders no row.
    let unchanged = state.whole_body.as_ref().is_some_and(|whole| whole.inputs == inputs);
    request_probe::note(|probe| probe.listing_body_memo_hit = Some(unchanged));
    if unchanged {
      let whole =
        state.whole_body.as_mut().expect("the body is rendered when the inputs are unchanged");
      whole.source = ListingSource::of(rows, shared, derived, sequence_fields);
    } else {
      #[cfg(test)]
      {
        state.render_calls += inputs.len();
      }
      let values = match inputs
        .iter()
        .map(|row| render_row(store, row, projection))
        .collect::<StoreResult<Vec<_>>>()
      {
        Ok(values) => values,
        Err(error) => {
          return charliebot_compat::responses::internal_error("RuntimeError", error.to_string());
        }
      };
      let body = Bytes::from(charliebot_compat::json::fast_json_bytes(&Value::Array(values)));
      let tag = entity_tag(&body);
      state.whole_body = Some(WholeListingBody {
        source: ListingSource::of(rows, shared, derived, sequence_fields),
        inputs,
        body,
        tag,
        compressed: None,
      });
    }
  }
  drop(rendering);
  let whole = state.whole_body.as_ref().expect("the body is rendered when the inputs changed");
  let Some(coding) = encoding.compressed() else {
    return json_bytes_response(whole.body.clone());
  };
  let tag = coded_entity_tag(&whole.tag, coding);
  let _compressing = Lap::start(|p| &mut p.body_compress);
  let compressed = kept_whole_form(memos, state, coding, |plain| match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(plain),
    CompressedEncoding::Zstd => zstd_dynamic_body(plain),
    CompressedEncoding::Brotli => brotli_form::memo_body(plain),
  });
  coded_response(APPLICATION_JSON, compressed, coding, &tag)
}

/// The compressed form of the whole listing body the state holds: the form it keeps for that body, or `compress`'s
/// output kept for the next request. The compression runs with the state lock released; the form is kept only while the
/// state still holds this body.
fn kept_whole_form(
  memos: &SessionsListMemos,
  state: MutexGuard<'_, SessionsListMemoState>,
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Bytes {
  let body =
    state.whole_body.as_ref().expect("the body is rendered before its form is read").body.clone();
  kept_form::serve_locked(
    &memos.state,
    state,
    body,
    |state, body| {
      state
        .whole_body
        .as_ref()
        .filter(|whole| is_same_body(&whole.body, body))
        .and_then(|whole| CachedEncoding::held(&whole.compressed, coding))
    },
    |body| compress(&body[..]),
    |state, body, bytes| match state
      .whole_body
      .as_mut()
      .filter(|whole| is_same_body(&whole.body, &body))
    {
      Some(whole) => CachedEncoding::keep(&mut whole.compressed, coding, bytes),
      None => bytes,
    },
  )
}

mod compact;
#[cfg(test)]
mod whole_form_tests;

pub use compact::{CompactListingMemo, ListingForm};

/// The ids a row-refresh request names, or `None` for a full-list request.
pub fn row_refresh_ids(request: &Request<Body>) -> Option<Vec<String>> {
  Query::new(request).get("ids").map(crate::api::parse_session_ids)
}

/// The row refresh body: the compact column text of the rows of `page` that `ids` name. It also carries the ids the
/// page no longer holds, as `{"sessions": <column text>, "gone": [...]}`.
///
/// The rows take the full listing's compact form, so the sidebar merges them into its painted list with the same
/// decoding and the same epoch-minute times. The row memo is local to this call: a refresh names a few rows, and the
/// whole-listing memo keys on the full page.
pub fn row_refresh_text(store: &Store, page: &PageRows, ids: &[String]) -> StoreResult<String> {
  // The named rows come from the page's id index, so a refresh of a full Workspace does not walk the corpus. The ids
  // the page no longer holds come back in `gone`.
  let named = page.rows_named(ids);
  row_refresh_text_for(
    store,
    &named,
    page.derived(),
    &page.sequence_fields,
    ids,
    LISTING_PROJECTION,
  )
}

/// The row refresh body of one sidebar view: the named rows the view lists, in the compact column form, plus the ids it
/// no longer lists.
///
/// Each view passes the projection its full list renders, so a refreshed row replaces a painted one field for field.
/// The row memo is local to this call: a refresh names a few rows, and the whole-listing memo keys on the full page.
pub fn row_refresh_text_for(
  store: &Store,
  rows: &[Arc<SessionMetadata>],
  derived: &Arc<DerivedSidebarMap>,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  ids: &[String],
  projection: SidebarProjection,
) -> StoreResult<String> {
  let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
  let rows: Vec<Arc<SessionMetadata>> =
    rows.iter().filter(|row| wanted.contains(row.id.as_str())).cloned().collect();
  let present: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
  let gone: Vec<&str> =
    ids.iter().map(String::as_str).filter(|id| !present.contains(*id)).collect();
  let subset = PageRows {
    index: page_row_index(&rows),
    rows: Arc::new(rows),
    derived: Arc::clone(derived),
    sequence_fields: sequence_fields
      .iter()
      .filter(|(id, _)| present.contains(id.as_str()))
      .map(|(id, fields)| (id.clone(), fields.clone()))
      .collect(),
  };
  let columns = page_json_text(
    store,
    &subset,
    None,
    PageRowsScope::EveryRow,
    &PageRowsMemo::default(),
    projection,
    RowSchema::Listing,
    None,
  )?;
  let gone = serde_json::to_string(&gone).expect("a list of session ids serializes");
  Ok(format!(r#"{{"sessions":{columns},"gone":{gone}}}"#))
}

/// The fields one search row carries, in the order its columns are written. Each one is read by the sidebar's row
/// renderer, so a search row paints as the same session's listing row does.
pub const SEARCH_FIELDS: [&str; 29] = [
  ID_FIELD,
  "name",
  "status",
  "profile",
  UPDATED_AT_FIELD,
  "starred",
  "group",
  TASK_PARENT_ID_FIELD,
  "backend",
  POOL,
  POOL_MEMBER_FIELD,
  NATIVE_MODEL,
  THINKING_SINCE,
  HAS_RUNNING_TASKS,
  WORK_STATE,
  HAS_UNREAD,
  HAS_PENDING_TRIGGER,
  PENDING_TRIGGER_COUNT,
  NEXT_TRIGGER_AT,
  HAS_PENDING_PLAN_APPROVAL,
  HAS_WAITING_ITEMS,
  SCHEDULE_TASK,
  SCHEDULE_ENABLED,
  SCHEDULE_CRON,
  SCHEDULE_TIMEZONE,
  SCHEDULE_NEXT_RUN,
  SCHEDULE_ALLOW_FAILURE,
  TASK_SCHEDULE_SLOTS,
  CHANNEL_PLATFORM,
];

/// The search answer's rows in the sidebar's column form, with [`SEARCH_FIELDS`] as its columns, plus a `task_state`
/// column when a row carries that field.
///
/// Each row takes the listing's row pipeline, so a search row carries the fields the same session's listing row does.
/// The sidebar decodes the text with the expander its listing uses. The flags and the status are written as
/// [`render_row`] and [`compact_page_fields`] leave them: `has_waiting_items` and `has_pending_plan_approval` are
/// booleans on every row, and an archived row keeps `status`.
pub(crate) fn search_columns_text(
  store: &Store,
  rows: &[Arc<SessionMetadata>],
  derived: &DerivedSidebarMap,
  sequence_fields: &HashMap<String, Map<String, Value>>,
) -> StoreResult<String> {
  let mut texts = Vec::with_capacity(rows.len());
  for row in row_inputs(store, rows, derived, sequence_fields, LISTING_PROJECTION)? {
    let mut value = render_row(store, &row, LISTING_PROJECTION)?;
    value
      .as_object_mut()
      .expect("a listing row is an object")
      .retain(|field, _| SEARCH_FIELDS.contains(&field.as_str()) || field == TASK_STATE);
    compact_page_fields(&mut value, &row.meta);
    texts.push(Arc::new(PageRowText::of(value)));
  }
  let mut columns = SEARCH_FIELDS.to_vec();
  if rows.iter().any(|row| derived.get(&row.id).is_some_and(|entry| entry.contains_key(TASK_STATE)))
  {
    columns.push(TASK_STATE);
  }
  Ok(page_columns_text(&texts, None, Some(&columns)))
}

pub(crate) fn listed_values(
  store: &Store,
  rows: &[Arc<SessionMetadata>],
  derived: &DerivedSidebarMap,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  projection: SidebarProjection,
) -> StoreResult<Vec<Value>> {
  row_inputs(store, rows, derived, sequence_fields, projection)?
    .iter()
    .map(|row| render_row(store, row, projection))
    .collect()
}

/// One listing row rendered from its inputs.
fn render_row(store: &Store, row: &RowInputs, projection: SidebarProjection) -> StoreResult<Value> {
  let mut value = metadata_value(store, &row.meta)?;
  apply_sidebar_fields(&mut value, row, projection);
  apply_listing_fields(&mut value, row.listing.clone().unwrap_or_default());
  drop_null_fields(&mut value);
  Ok(value)
}

/// Leave out the fields a row holds at null.
///
/// Most sessions leave most of their metadata fields at their default, so a row's null fields carry no value and a
/// client reads a missing field as null. Every truth test, `||` default and null check answers the same for the two.
/// A field with any other value stays, so a client that reads its own value — `name`, `created_at`, a false flag —
/// takes the same bytes as before. On the 7,160-session mock home a row keeps 18 of its 50 fields. The listing body
/// falls from 8.6 MB to 3.6 MB, and its gzip form from 468 KB to 373 KB.
fn drop_null_fields(value: &mut Value) {
  let object = value.as_object_mut().expect("a session metadata value is an object");
  object.retain(|_, value| !value.is_null());
}

#[cfg(test)]
mod tests;
