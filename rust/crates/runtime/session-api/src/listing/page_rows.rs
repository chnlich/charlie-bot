//! The page rows' sidebar text: each session row's fields, written as the column form the page and the listing
//! routes send. The whole listing and the compact listing both render through this module, so it is the leaf they
//! share rather than either of them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use charliebot_agents::pool_display::{session_metadata_shown, show_display_member};
use charliebot_core::event_types::POOL;
use charliebot_services::thread_origin::platform_of;
use charliebot_store::metadata::{
  CREATED_AT_FIELD, HAS_PENDING_TRIGGER, HAS_RUNNING_TASKS, HAS_UNREAD, LAST_VIEWED_AT,
  NEXT_TRIGGER_AT, PENDING_TRIGGER_COUNT, ROUND_RATINGS, RUN_BACKEND, SCHEDULE_ENABLED,
  SCHEDULE_FIELDS, SCHEDULE_TASK, SCHEMA_VERSION_FIELD, SessionMetadata, TASK_PARENT_ID_FIELD,
  TASK_STATE, THINKING_SINCE, TaskProfile, UPDATED_AT_FIELD, UtcDateTime, WORK_STATE,
};
use charliebot_store::request_probe::{self, Lap, timed};
use charliebot_store::sidebar_state::{
  HAS_PENDING_PLAN_APPROVAL, HAS_WAITING_ITEMS, KEEP_IMPROVING, LISTENER_FIELD,
};
use charliebot_store::{Store, StoreResult};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::page_phases::PagePhases;
use crate::sidebar::{DerivedSidebarMap, insert_keep_improving};

/// The fields one sidebar row renders: which derived facts it carries and whether it names the run's backend.
#[derive(Clone, Copy)]
pub struct SidebarProjection {
  pub include_running: bool,
  pub include_trigger: bool,
  pub include_waiting: bool,
  pub display_backend: bool,
  pub include_run_backend: bool,
}

/// What one sidebar row renders from: its metadata, its derived overlay, its busy mark, its run and display backends,
/// the pool its backend names, and the controller's listing fields. Rows with equal inputs render equal values.
pub(crate) struct RowInputs {
  pub(super) meta: Arc<SessionMetadata>,
  pub(super) derived: Option<Arc<Map<String, Value>>>,
  pub(super) thinking_since: Value,
  pub(super) run_backend: Option<String>,
  pub(super) display_backend: Option<String>,
  pub(super) pool: Option<String>,
  pub(super) listing: Option<Map<String, Value>>,
}

impl PartialEq for RowInputs {
  /// Equal when every input still names the same value.
  ///
  /// The metadata compares by identity. The store hands out one shared, immutable row for as long as its content
  /// holds, so another pointer means other content while the same pointer means an equal row. Reading it by content
  /// instead compares every field of every row's metadata on each request of a listing or a page.
  ///
  /// The derived overlay compares by content. A rebuilt overlay hands out new maps for rows whose derived state did
  /// not move, so the memo still serves the row it rendered before.
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.meta, &other.meta)
      && self.derived == other.derived
      && self.thinking_since == other.thinking_since
      && self.run_backend == other.run_backend
      && self.display_backend == other.display_backend
      && self.pool == other.pool
      && self.listing == other.listing
  }
}

/// The sidebar corpus: the active rows the Workspace page lists, with their overlays.
///
/// The chat page renders these rows into its sidebar text, and the listing route answers them as JSON.
pub struct PageRows {
  pub(super) rows: Arc<Vec<Arc<SessionMetadata>>>,
  /// Each listed id's position in `rows`, built with the rows.
  ///
  /// A row refresh names a few ids and merges those rows alone. Walking the corpus to find them hashed every listed
  /// id, and hashing 7,160 ids cost more than rendering the rows it found.
  pub(super) index: Arc<HashMap<String, u32>>,
  pub(super) derived: Arc<DerivedSidebarMap>,
  pub(super) sequence_fields: HashMap<String, Map<String, Value>>,
}

impl PageRows {
  /// The corpus rows, in listing order.
  pub fn rows(&self) -> &[Arc<SessionMetadata>] {
    &self.rows
  }

  /// The rows `ids` name, in page order.
  pub(super) fn rows_named(&self, ids: &[String]) -> Vec<Arc<SessionMetadata>> {
    let mut found: Vec<u32> =
      ids.iter().filter_map(|id| self.index.get(id.as_str()).copied()).collect();
    found.sort_unstable();
    found.dedup();
    found.into_iter().map(|index| Arc::clone(&self.rows[index as usize])).collect()
  }

  /// The derived sidebar overlay of each row.
  pub fn derived(&self) -> &Arc<DerivedSidebarMap> {
    &self.derived
  }

  /// The sequence controllers' listing fields of the rows they bind.
  pub fn sequence_fields(&self) -> &HashMap<String, Map<String, Value>> {
    &self.sequence_fields
  }
}

/// A sidebar listing's row projection: running, trigger, plan and waiting state, and no run backend.
pub const LISTING_PROJECTION: SidebarProjection = SidebarProjection {
  include_running: true,
  include_trigger: true,
  include_waiting: true,
  display_backend: true,
  include_run_backend: false,
};

/// The session value a sidebar row starts from.
///
/// The page renders the stored metadata without `task.goal`: no page code reads the goal from a row (the task-context
/// modal fetches the session detail and reads its web status). A listing route renders the response model's form,
/// [`metadata_value`], which also names the chat platform.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowSchema {
  Page,
  Listing,
  /// The session-move picker's rows: the id, name, profile and task parent its candidate walk reads, and no other
  /// field.
  Move,
}

impl RowSchema {
  pub(super) fn value(self, store: &Store, meta: &SessionMetadata) -> StoreResult<Value> {
    match self {
      // The page keeps the stored form, with the member shown and without `task.goal`: no page code reads the goal
      // from a row.
      RowSchema::Page => {
        let mut value = session_metadata_shown(store, meta);
        remove_task_goal(&mut value);
        insert_channel_platform(
          value.as_object_mut().expect("session metadata serializes to an object"),
          meta,
        );
        Ok(value)
      }
      RowSchema::Listing => metadata_value(store, meta),
      RowSchema::Move => {
        let mut value = metadata_value(store, meta)?;
        let object = value.as_object_mut().expect("session metadata serializes to an object");
        object.retain(|field, _| MOVE_FIELDS.contains(&field.as_str()));
        Ok(value)
      }
    }
  }

  /// Whether the row carries the sidebar's derived fields and the page's own form of them.
  fn carries_page_form(self) -> bool {
    !matches!(self, RowSchema::Move)
  }
}

/// The fields the session-move picker reads. It labels a choice by name, keeps the manager rows, walks the task
/// parents to drop the moved session's descendants, and names the chosen parent by id. The status flags ride along
/// because every listing shape carries them.
pub(super) const MOVE_FIELDS: [&str; 5] =
  [ID_FIELD, "name", "profile", TASK_PARENT_ID_FIELD, HAS_WAITING_ITEMS];

/// The page's whole sidebar text and the inputs it rendered from.
struct WholePageText {
  source: PageTextSource,
  inputs: Vec<RowInputs>,
  clear_unread: Option<String>,
  /// The session the text's first screen kept visible, which picks the rows the text carries.
  active: Option<String>,
  text: Arc<String>,
}

/// The corpus one page text rendered from, compared before the per-row inputs are rebuilt.
///
/// The rows compare by pointer. The store hands out one shared, immutable row while its content holds, so another
/// pointer means other content while the same pointer means an equal row. The derived overlays compare by pointer
/// too. Their builder keeps one map until a sidebar input moves, and every move bumps the generation that keys the
/// map, so the same map means the same overlays. The controllers build a fresh field map per request, so their
/// fields compare by value. Every other input a row reads from the store (busy state, run backend) moves through a
/// sidebar dirty mark, which also rebuilds the derived map.
struct PageTextSource {
  rows: Arc<Vec<Arc<SessionMetadata>>>,
  derived: Arc<DerivedSidebarMap>,
  sequence_fields: HashMap<String, Map<String, Value>>,
}

impl PageTextSource {
  fn of(page: &PageRows) -> Self {
    Self {
      rows: Arc::clone(&page.rows),
      derived: Arc::clone(&page.derived),
      sequence_fields: page.sequence_fields.clone(),
    }
  }

  fn holds(&mut self, page: &PageRows) -> bool {
    // The corpus arrives as one shared allocation. `active_page_rows` hands out the memoized list until an input
    // that shapes it moves, so the same pointer is the same rows and the same order. Comparing the rows one by one
    // walked all of them on every request. A rebuilt corpus that holds equal rows in a new allocation still matches,
    // and the source takes that allocation so the next request pays one comparison.
    let rows_hold = if Arc::ptr_eq(&self.rows, &page.rows) {
      true
    } else {
      let equal = self.rows.len() == page.rows.len()
        && self.rows.iter().zip(page.rows.iter()).all(|(a, b)| Arc::ptr_eq(a, b));
      if equal {
        self.rows = Arc::clone(&page.rows);
      }
      equal
    };
    rows_hold
      && Arc::ptr_eq(&self.derived, &page.derived)
      && self.sequence_fields == page.sequence_fields
  }
}

/// The chat page's rendered sidebar texts.
///
/// Every page request renders the same rows from the same inputs, so the memo serves the whole sidebar text until one
/// of the inputs [`page_client_value`] reads moves. A row whose inputs did not move keeps its fields across a rebuild,
/// so one changed row costs one row render rather than the whole sidebar. The memo holds the page's whole sidebar
/// text, about as much memory as one response body.
#[derive(Default)]
pub struct PageRowsMemo {
  state: Mutex<PageRowsMemoState>,
  /// The first screen's corpus-shaped parts, which every open session shares.
  screen: Mutex<Option<FirstScreenShape>>,
  #[cfg(test)]
  renders: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct PageRowsMemoState {
  rows: HashMap<String, Arc<PageRowText>>,
  whole: Option<WholePageText>,
}

impl PageRowsMemo {
  #[cfg(test)]
  pub(super) fn render_calls(&self) -> usize {
    self.renders.load(std::sync::atomic::Ordering::Relaxed)
  }
}

/// Which rows a page's column text carries.
#[derive(Clone, Copy)]
pub(crate) enum PageRowsScope<'a> {
  /// Every row of the corpus, as the listing routes answer.
  EveryRow,
  /// The rows the chat page's sidebar paints before the reader expands a group ([`PageFirstScreen`]).
  FirstScreen { active: Option<&'a str> },
}

impl<'a> PageRowsScope<'a> {
  /// The open session whose row the first screen keeps visible.
  fn active(&self) -> Option<&'a str> {
    match self {
      Self::EveryRow => None,
      Self::FirstScreen { active } => *active,
    }
  }
}

/// One row projection of the sidebar corpus as its column text.
///
/// The text carries the fields of `projection` over the session value of `schema`, so each pair needs a memo of its
/// own. A memo serves the pair it filled from, and another projection or schema renders other values.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page_json_text(
  store: &Store,
  page: &PageRows,
  clear_unread: Option<&str>,
  scope: PageRowsScope<'_>,
  memo: &PageRowsMemo,
  projection: SidebarProjection,
  schema: RowSchema,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<Arc<String>> {
  // The corpus check answers the common request before it walks every row's inputs. It proves every input the text
  // reads still holds, so the text it returns is the text a rebuild would render.
  let active = scope.active();
  {
    let mut state = timed(|p| &mut p.memo_lock_wait, || memo.state.lock())
      .expect("the page row memo mutex is not poisoned");
    if let Some(whole) = &mut state.whole
      && whole.clear_unread.as_deref() == clear_unread
      && whole.active.as_deref() == active
      && whole.source.holds(page)
    {
      request_probe::note(|probe| probe.rows_memo_hit = Some(true));
      PagePhases::note(phases.as_deref_mut(), |p| p.rows_memo_hit = Some(true));
      return Ok(Arc::clone(&whole.text));
    }
  }
  let reading = Lap::start(|p| &mut p.row_render);
  let screen = match scope {
    PageRowsScope::EveryRow => None,
    PageRowsScope::FirstScreen { active } => Some(PageFirstScreen::of(page, active, &memo.screen)),
  };
  let kept_rows: Option<Vec<Arc<SessionMetadata>>> = screen
    .as_ref()
    .map(|screen| screen.kept.iter().map(|&index| Arc::clone(&page.rows[index])).collect());
  let selected_rows = kept_rows.as_deref().unwrap_or(page.rows.as_slice());
  let inputs_started = Instant::now();
  let inputs = row_inputs(store, selected_rows, &page.derived, &page.sequence_fields, projection);
  PagePhases::record_lap(phases.as_deref_mut(), inputs_started, |p| &mut p.sidebar_inputs_ms);
  let inputs = inputs?;
  drop(reading);
  let mut state = timed(|p| &mut p.memo_lock_wait, || memo.state.lock())
    .expect("the page row memo mutex is not poisoned");
  let _rendering = Lap::start(|p| &mut p.row_render);
  if let Some(whole) = &state.whole
    && whole.clear_unread.as_deref() == clear_unread
    && whole.active.as_deref() == active
    && whole.inputs == inputs
  {
    request_probe::note(|probe| probe.rows_memo_hit = Some(true));
    PagePhases::note(phases.as_deref_mut(), |p| p.rows_memo_hit = Some(true));
    return Ok(Arc::clone(&whole.text));
  }
  request_probe::note(|probe| probe.rows_memo_hit = Some(false));
  PagePhases::note(phases, |p| p.rows_memo_hit = Some(false));
  let previous: HashMap<String, RowInputs> =
    state.whole.take().map_or_else(HashMap::new, |whole| {
      whole.inputs.into_iter().map(|row| (row.meta.id.clone(), row)).collect()
    });
  let current: HashSet<&str> = inputs.iter().map(|row| row.meta.id.as_str()).collect();
  state.rows.retain(|session_id, _| current.contains(session_id.as_str()));
  let mut rows = Vec::with_capacity(inputs.len());
  for row in &inputs {
    let clear = clear_unread == Some(row.meta.id.as_str());
    let inputs_moved = previous.get(row.meta.id.as_str()) != Some(row);
    if !clear
      && !inputs_moved
      && let Some(row_text) = state.rows.get(row.meta.id.as_str())
    {
      rows.push(Arc::clone(row_text));
      continue;
    }
    #[cfg(test)]
    memo.renders.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let row_text =
      Arc::new(PageRowText::of(page_client_value(store, row, clear, projection, schema)?));
    if clear {
      // The active row renders without its unread mark, so its fields cannot answer an ordinary request. A row whose
      // inputs moved drops its older fields here, which keeps them from serving the next request with them.
      if inputs_moved {
        state.rows.remove(row.meta.id.as_str());
      }
    } else {
      state.rows.insert(row.meta.id.clone(), Arc::clone(&row_text));
    }
    rows.push(row_text);
  }
  let text = Arc::new(page_columns_text(&rows, screen.as_ref(), None));
  state.whole = Some(WholePageText {
    source: PageTextSource::of(page),
    inputs,
    clear_unread: clear_unread.map(str::to_string),
    active: active.map(str::to_string),
    text: Arc::clone(&text),
  });
  Ok(text)
}

/// One page row's fields as the JSON text each field carries.
///
/// The page's text is written by field, so a row splits into its fields once and the column writer reads the texts
/// back. The fragments hold about the bytes the row's object text held, so the memo's memory stays at one sidebar
/// text rather than a value tree of it.
pub(super) struct PageRowText {
  fields: Vec<(String, String)>,
}

impl PageRowText {
  /// The fragments of one page row's value.
  pub(super) fn of(value: Value) -> Self {
    let fields = value
      .as_object()
      .expect("a page row is a JSON object")
      .iter()
      .map(|(field, cell)| (field.clone(), charliebot_compat::jinja::tojson_text(cell)))
      .collect();
    Self { fields }
  }

  /// The JSON text of one field, or `None` when the row leaves the field out.
  fn cell(&self, field: &str) -> Option<&str> {
    self.fields.iter().find(|(name, _)| name == field).map(|(_, text)| text.as_str())
  }
}

/// The key under which the page declares the encoding of each column it encoded.
pub(super) const COLUMN_ENCODING_KEY: &str = "$encoded";

/// The encoding of the page's `id` column: the ids' 16-byte UUID values travel in row order as one base64url string.
/// A home whose ids are not all canonical UUIDs carries one cell per row instead. A canonical UUID keeps its 16 bytes
/// in base64url there, and any other id is `~` followed by its text.
pub(super) const UUID_ENCODING: &str = "uuid-b64";

/// The encoding of the page's `updated_at` column: the first row carries its epoch minutes, and every later row the
/// difference from the row before it.
pub(super) const DELTA_ENCODING: &str = "delta";

/// The page's `id` field, whose UUIDs travel in [`UUID_ENCODING`].
pub(super) const ID_FIELD: &str = "id";

/// The key under which the page declares which rows its listing covers.
pub(super) const FIRST_SCREEN_KEY: &str = "$screen";

/// The roots each group's first screen may carry: the most a sidebar of any window paints.
///
/// The sidebar fills its own height with rows, so the number it paints follows the window.
/// `web/static/js/sidebar/groups.js` measures its list and takes the roots that fit, up to
/// `GROUP_SESSION_PREVIEW_MAX`. The page carries this many roots per group, with their descendants, so a tall
/// window has rows to paint without another request. A drift leaves spare rows in the page, or paints the rows
/// the page carries, never a broken row.
const SIDEBAR_SCREEN_CAPACITY: usize = 20;

/// The rows the chat page's sidebar paints on its first screen, and the rows each group holds.
///
/// The sidebar groups its rows by the session's `group` and paints the roots of each group with their descendants
/// that fit its list, up to [`SIDEBAR_SCREEN_CAPACITY`]. A root with a bound schedule task always shows, and the
/// open session's root and subtree always show. Every other row is hidden behind the group's "Show all" toggle, so
/// the page does not carry it: the reader's expansion fetches the full listing. A tree with a waiting row is carried
/// too, painted or not: the sidebar's row refresh tells a waiting row that leaves the list by the row it holds.
///
/// A row's group is its root's `group`, so a group's count is the sum of its roots' subtree sizes.
pub(crate) struct PageFirstScreen {
  /// Indices into the page's rows of the rows the first screen paints, in listing order.
  pub(super) kept: Vec<usize>,
  /// The row count of each group's trees, keyed by the group key (the empty string for the keyless bucket).
  pub(super) counts: BTreeMap<String, usize>,
  /// Whether the page leaves rows out, which the sidebar reads as "Show all fetches the rest".
  pub(super) partial: bool,
}

impl PageFirstScreen {
  /// The first screen of `page` with `active` kept visible, over the shape `screen` memoizes.
  ///
  /// Only the open session's root picks which roots the screen keeps. Every other part — each row's root, each root's
  /// subtree size and schedule flag, each group's roots and total — follows the corpus alone. The shape is therefore
  /// built once while the corpus holds, and a page that names another session reads it.
  pub(super) fn of(
    page: &PageRows,
    active: Option<&str>,
    screen: &Mutex<Option<FirstScreenShape>>,
  ) -> Self {
    let rows = page.rows();
    let mut held = screen.lock().expect("the first-screen memo mutex is not poisoned");
    if !held.as_mut().is_some_and(|shape| shape.source.holds(page)) {
      *held = Some(FirstScreenShape::of(page));
    }
    let shape = held.as_ref().expect("the shape was built from this page");
    let active_root = active
      .and_then(|id| page.index.get(id).copied())
      .and_then(|index| shape.root_of[index as usize]);
    let mut kept_roots: Vec<bool> = vec![false; rows.len()];
    for roots in shape.group_roots.values() {
      let mut rank = 0;
      for &root in roots {
        let root = root as usize;
        let in_preview = !shape.has_task[root] && rank < SIDEBAR_SCREEN_CAPACITY;
        if !shape.has_task[root] {
          rank += 1;
        }
        if in_preview
          || shape.has_task[root]
          || shape.has_waiting[root]
          || Some(root as u32) == active_root
        {
          kept_roots[root] = true;
        }
      }
    }
    let kept: Vec<usize> = (0..rows.len())
      .filter(|&index| shape.root_of[index].is_some_and(|root| kept_roots[root as usize]))
      .collect();
    Self { partial: kept.len() < rows.len(), kept, counts: shape.counts.clone() }
  }
}

/// The first screen's parts that follow the corpus alone, kept while the page's rows and overlays hold.
///
/// Building them walked every row: it resolved each row's parent, the subtree of each root and the roots of each
/// group. A page renders its first screen again whenever the open session changes, so a page request that names
/// another session paid that walk on every render.
pub(super) struct FirstScreenShape {
  source: PageTextSource,
  /// Each row's root, or `None` for a row no root reaches.
  root_of: Vec<Option<u32>>,
  /// The root rows of each group, in listing order.
  group_roots: BTreeMap<String, Vec<u32>>,
  /// The row count of each group's trees.
  counts: BTreeMap<String, usize>,
  /// Whether each row's root carries a schedule task. Only a root's entry is read.
  has_task: Vec<bool>,
  /// Whether each root's tree holds a row with a Waiting on you item. Only a root's entry is read.
  has_waiting: Vec<bool>,
}

impl FirstScreenShape {
  fn of(page: &PageRows) -> Self {
    let rows = page.rows();
    // A row nests under its `task_parent_id` when the page lists that parent, as the sidebar's tree does.
    let parent: Vec<Option<u32>> = rows
      .iter()
      .map(|row| row.task_parent_id.as_deref().and_then(|id| page.index.get(id).copied()))
      .collect();
    let group: Vec<&str> = rows.iter().map(|row| row.group.as_deref().unwrap_or("")).collect();
    let has_task: Vec<bool> = rows
      .iter()
      .map(|row| {
        page
          .sequence_fields()
          .get(row.id.as_str())
          .and_then(|fields| fields.get(SCHEDULE_TASK))
          .is_some_and(|value| !is_falsy(value))
      })
      .collect();
    let mut children: Vec<Vec<u32>> = vec![Vec::new(); rows.len()];
    let indexed_parents = parent.iter().enumerate();
    for (index, parent) in indexed_parents {
      if let Some(parent) = parent {
        children[*parent as usize].push(index as u32);
      }
    }
    let roots: Vec<u32> =
      (0..rows.len()).filter(|&index| parent[index].is_none()).map(|index| index as u32).collect();
    // Each row belongs to the root its parent chain reaches. A row no root reaches stays unowned, and the sidebar
    // does not paint it either: its renderer walks out from the roots.
    let mut root_of: Vec<Option<u32>> = vec![None; rows.len()];
    let mut root_sizes: HashMap<u32, usize> = HashMap::new();
    for &root in &roots {
      let mut size = 0;
      let mut stack = vec![root];
      while let Some(node) = stack.pop() {
        if root_of[node as usize].is_some() {
          continue;
        }
        root_of[node as usize] = Some(root);
        size += 1;
        stack.extend(children[node as usize].iter().copied());
      }
      root_sizes.insert(root, size);
    }
    let mut has_waiting = vec![false; rows.len()];
    for (row, root) in rows.iter().zip(&root_of) {
      let waiting =
        page.derived.get(row.id.as_str()).and_then(|fields| fields.get(HAS_WAITING_ITEMS));
      if let Some(root) = root
        && waiting == Some(&Value::Bool(true))
      {
        has_waiting[*root as usize] = true;
      }
    }
    let mut group_roots: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for &root in &roots {
      group_roots.entry(group[root as usize].to_string()).or_default().push(root);
    }
    let counts = group_roots
      .iter()
      .map(|(key, roots)| {
        (key.clone(), roots.iter().map(|root| root_sizes.get(root).copied().unwrap_or(0)).sum())
      })
      .collect();
    Self { source: PageTextSource::of(page), root_of, group_roots, counts, has_task, has_waiting }
  }
}

/// The page's row text: one array per field, in row order, holding `null` where a row leaves the field out.
///
/// Grouping the values by field shrinks the page: a gzip deflator finds the repetition inside one field's values
/// before any across interleaved rows. On the 7,160-session mock home the sidebar costs 453 KB of compressed bytes as
/// columns and 506 KB as row objects.
///
/// Two columns carry an encoding declared under [`COLUMN_ENCODING_KEY`]. [`UUID_ENCODING`] packs the ids' 16 bytes into
/// one string, since a base64url cell per row costs a deflator the same 22 bytes as the 36-character text.
/// [`DELTA_ENCODING`] stores `updated_at` as newest-first differences of epoch minutes, which a deflator packs tightly.
///
/// [`drop_falsy_fields`] leaves out each falsy field, null included, unless [`KEPT_FALSY_FIELDS`] names it.
///
/// `fixed` names the columns the text carries, in order, when a caller's shape is fixed: each named column is written
/// even where no row holds the field. `None` writes every field a row holds, sorted.
pub(super) fn page_columns_text(
  rows: &[Arc<PageRowText>],
  screen: Option<&PageFirstScreen>,
  fixed: Option<&[&str]>,
) -> String {
  let fields: Vec<&str> = match fixed {
    Some(fixed) => fixed.to_vec(),
    None => {
      let mut fields: Vec<&str> = Vec::new();
      let mut seen: HashSet<&str> = HashSet::new();
      for row in rows {
        for (field, _) in &row.fields {
          if seen.insert(field.as_str()) {
            fields.push(field.as_str());
          }
        }
      }
      fields.sort_unstable();
      fields
    }
  };
  let mut text = String::new();
  text.push('{');
  text.push_str(&charliebot_compat::jinja::tojson_text(&Value::String(
    COLUMN_ENCODING_KEY.to_string(),
  )));
  text.push(':');
  text.push_str(&charliebot_compat::jinja::tojson_text(&Value::Object(Map::from_iter([
    (ID_FIELD.to_string(), Value::String(UUID_ENCODING.to_string())),
    (UPDATED_AT_FIELD.to_string(), Value::String(DELTA_ENCODING.to_string())),
  ]))));
  if let Some(screen) = screen {
    text.push(',');
    text.push_str(&charliebot_compat::jinja::tojson_text(&Value::String(
      FIRST_SCREEN_KEY.to_string(),
    )));
    text.push(':');
    text.push_str(&charliebot_compat::jinja::tojson_text(&Value::Object(Map::from_iter([
      ("partial".to_string(), Value::Bool(screen.partial)),
      (
        "counts".to_string(),
        Value::Object(
          screen.counts.iter().map(|(key, count)| (key.clone(), Value::from(*count))).collect(),
        ),
      ),
    ]))));
  }
  for field in fields {
    text.push(',');
    text.push_str(&charliebot_compat::jinja::tojson_text(&Value::String(field.to_string())));
    text.push(':');
    match field {
      ID_FIELD => write_id_column(&mut text, rows),
      UPDATED_AT_FIELD => {
        text.push('[');
        write_updated_at_column(&mut text, rows);
        text.push(']');
      }
      _ => {
        text.push('[');
        write_plain_column(&mut text, rows, field);
        text.push(']');
      }
    }
  }
  text.push('}');
  text
}

/// One column's cells as their field's JSON text, with `null` where a row leaves the field out.
fn write_plain_column(text: &mut String, rows: &[Arc<PageRowText>], field: &str) {
  let indexed_rows = rows.iter().enumerate();
  for (index, row) in indexed_rows {
    if index > 0 {
      text.push(',');
    }
    text.push_str(row.cell(field).unwrap_or("null"));
  }
}

/// The `id` column in [`UUID_ENCODING`]: every id's 16 bytes, in row order, as one base64url string. A home
/// whose rows are not all canonical UUIDs carries one cell per row instead, so a row's exact id text survives.
fn write_id_column(text: &mut String, rows: &[Arc<PageRowText>]) {
  let mut ids = Vec::with_capacity(rows.len() * 16);
  for row in rows {
    let Some(cell) = row.cell(ID_FIELD) else {
      write_id_cells(text, rows);
      return;
    };
    let id: String = serde_json::from_str(cell).expect("an id cell is JSON text");
    match canonical_uuid(&id) {
      Some(bytes) => ids.extend_from_slice(&bytes),
      None => {
        write_id_cells(text, rows);
        return;
      }
    }
  }
  text.push('"');
  text.push_str(&URL_SAFE_NO_PAD.encode(&ids));
  text.push('"');
}

/// The `id` column as one cell per row. A canonical UUID is its 16 bytes in base64url, and any other id is `~`
/// and its text. A row that leaves the field out writes `null`.
fn write_id_cells(text: &mut String, rows: &[Arc<PageRowText>]) {
  text.push('[');
  let indexed_rows = rows.iter().enumerate();
  for (index, row) in indexed_rows {
    if index > 0 {
      text.push(',');
    }
    let Some(cell) = row.cell(ID_FIELD) else {
      text.push_str("null");
      continue;
    };
    let id: String = serde_json::from_str(cell).expect("an id cell is JSON text");
    match canonical_uuid(&id) {
      Some(bytes) => {
        text.push('"');
        text.push_str(&URL_SAFE_NO_PAD.encode(bytes));
        text.push('"');
      }
      None => {
        text.push_str(&charliebot_compat::jinja::tojson_text(&Value::String(format!("~{id}"))))
      }
    }
  }
  text.push(']');
}

/// The 16 bytes one id carries, when its text is the canonical UUID spelling.
///
/// The store holds and the routes name an id by its exact text, so only the canonical spelling may travel encoded.
/// `Uuid::parse_str` also accepts uppercase, simple, braced and URN spellings, and decoding those would hand the page
/// a different id string.
fn canonical_uuid(id: &str) -> Option<[u8; 16]> {
  match Uuid::parse_str(id) {
    Ok(uuid) if uuid.to_string() == id => Some(*uuid.as_bytes()),
    Ok(_) | Err(_) => None,
  }
}

/// The `updated_at` column in [`DELTA_ENCODING`]: the first value as it stands, then each difference.
fn write_updated_at_column(text: &mut String, rows: &[Arc<PageRowText>]) {
  let mut previous: Option<i64> = None;
  let indexed_rows = rows.iter().enumerate();
  for (index, row) in indexed_rows {
    if index > 0 {
      text.push(',');
    }
    let Some(cell) = row.cell(UPDATED_AT_FIELD) else {
      text.push_str("null");
      continue;
    };
    let value: i64 = cell.parse().expect("an updated_at cell is an integer");
    text.push_str(&previous.map_or(value, |previous| value - previous).to_string());
    previous = Some(value);
  }
}

/// One page row's value as its client reads it: every falsy field left out, then the fields it never reads, then the
/// values in the form the client uses.
///
/// The session value the row starts from is the caller's [`RowSchema`]. The test's expected-value helper builds its
/// compare values through this function, so it compares a text against the construction the route serves.
pub(super) fn page_client_value(
  store: &Store,
  row: &RowInputs,
  clear_unread: bool,
  projection: SidebarProjection,
  schema: RowSchema,
) -> StoreResult<Value> {
  let mut value = page_row_value(store, row, clear_unread, projection, schema)?;
  drop_falsy_fields(&mut value);
  if schema.carries_page_form() {
    drop_unread_fields(&mut value);
    compact_page_fields(&mut value, &row.meta);
  }
  Ok(value)
}

/// One row's value: the session's metadata with its sidebar and controller fields.
fn page_row_value(
  store: &Store,
  row: &RowInputs,
  clear_unread: bool,
  projection: SidebarProjection,
  schema: RowSchema,
) -> StoreResult<Value> {
  let mut value = schema.value(store, &row.meta)?;
  if schema.carries_page_form() {
    apply_sidebar_fields(&mut value, row, projection);
    apply_listing_fields(&mut value, row.listing.clone().unwrap_or_default());
    if clear_unread {
      value
        .as_object_mut()
        .expect("a session metadata value is an object")
        .insert(HAS_UNREAD.to_string(), Value::Bool(false));
    }
  } else {
    // The picker's form carries the status flags beside its fields, so every listing shape answers them.
    insert_status_flags(value.as_object_mut().expect("a session metadata value is an object"), row);
  }
  Ok(value)
}

/// Fields the page keeps even when their value is falsy.
///
/// The client reads these values themselves rather than their truth. It renders `name` literally, so an absent name
/// prints "undefined" in the sidebar. It draws a schedule as disabled only for `schedule_enabled` false, so an
/// absent value would draw the schedule as enabled. Every listing shape carries `has_waiting_items` as a boolean, so
/// a row the flag is false on keeps it.
const KEPT_FALSY_FIELDS: [&str; 3] = ["name", SCHEDULE_ENABLED, HAS_WAITING_ITEMS];

/// Leave out every field the page's client reads as falsy: null, false, zero and the empty string.
///
/// The page carries each row's whole metadata, and most sessions leave most of its fields at their default. On the
/// 7,160-session mock home a row keeps 10 of its 49 fields. The client reads a missing field as undefined, which
/// every falsy test (a condition, `||`, `!!`, `|| 0`) treats like null, false or zero. So an omitted field changes
/// no decision it takes. The sidebar text falls from 9.2 MB to 2.0 MB, and the page body from 695 KB to 577 KB
/// compressed.
pub(super) fn drop_falsy_fields(value: &mut Value) {
  let object = value.as_object_mut().expect("a session metadata value is an object");
  object.retain(|field, value| KEPT_FALSY_FIELDS.contains(&field.as_str()) || !is_falsy(value));
}

/// The fields of a page row that no page client reads: the session's stored metadata schema version.
///
/// The page's rows feed the sidebar and the session views under `web/static/js`, and none of them reads the field.
/// The tree listing orders and pages by `created_at` on the server, and `schema_version` is the store's own
/// compatibility marker. The quiet fold's clock reads `created_at`, so it stays on the row in epoch minutes.
pub(super) const UNREAD_PAGE_FIELDS: [&str; 1] = [SCHEMA_VERSION_FIELD];

/// Leave out the fields no page client reads, and an empty `round_ratings`.
///
/// A row's `round_ratings` is an object of rounds the user rated, so a session with ratings keeps it. The page's
/// client reads the field as `session.round_ratings || {}`, which draws an absent field exactly like an empty map.
/// On the mock home every session's map is empty, and the field's 121,720 bytes of the sidebar text carry no value.
fn drop_unread_fields(value: &mut Value) {
  let object = value.as_object_mut().expect("a session metadata value is an object");
  object.retain(|field, value| {
    if UNREAD_PAGE_FIELDS.contains(&field.as_str()) {
      return false;
    }
    !(field.as_str() == ROUND_RATINGS
      && value.as_object().is_some_and(|ratings| ratings.is_empty()))
  });
}

/// The page's own presence and form of the row values the client fixes.
///
/// The sidebar reads an absent status as active, so an active row drops its `status`. An archived row keeps
/// `status: "archived"`, which the search answer carries beside its active rows. A task-tree row's `work_state` paints
/// an indicator only for `waiting`, and `idle` is the client's own default, so an idle row drops it while any other
/// state stays.
///
/// The client formats a row's time with `relativeTime` at minute precision and sorts by the same instant, so epoch
/// minutes carry everything it reads. `created_at` and `last_viewed_at` take the same form for the quiet fold's clock. On the 7,160-session
/// mock home the ISO text costs 54 KB of the sidebar's compressed bytes and epoch minutes cost 25 KB.
pub(super) fn compact_page_fields(value: &mut Value, meta: &SessionMetadata) {
  let object = value.as_object_mut().expect("a session metadata value is an object");
  if object.get("status").and_then(Value::as_str) == Some("active") {
    object.remove("status");
  }
  if object.get(WORK_STATE).and_then(Value::as_str) == Some("idle") {
    object.remove(WORK_STATE);
  }
  let epoch_minute =
    |time: UtcDateTime| Value::from(time.into_inner().unix_timestamp().div_euclid(60));
  object.insert(UPDATED_AT_FIELD.to_string(), epoch_minute(meta.updated_at));
  object.insert(CREATED_AT_FIELD.to_string(), epoch_minute(meta.created_at));
  if let Some(viewed_at) = meta.last_viewed_at
    && object.contains_key(LAST_VIEWED_AT)
  {
    object.insert(LAST_VIEWED_AT.to_string(), epoch_minute(viewed_at));
  }
}

/// Whether *value* is a value the page's client reads as falsy: null, false, zero or the empty string.
///
/// An empty array or object stays, because JavaScript reads it as truthy while a missing field is undefined.
fn is_falsy(value: &Value) -> bool {
  match value {
    Value::Null => true,
    Value::Bool(flag) => !*flag,
    Value::Number(number) => number.as_f64().is_some_and(|number| number == 0.0),
    Value::String(text) => text.is_empty(),
    Value::Array(_) | Value::Object(_) => false,
  }
}

/// The response key of the chat platform a session is bound to (`slack`, `discord`, `feishu`). It is absent for a
/// session bound to no chat thread.
pub const CHANNEL_PLATFORM: &str = "channel_platform";

/// The metadata rendered as the response model does, excluding `task.goal`. `channel_platform` names the platform of a
/// chat-thread session, so a sidebar row never reads the platform origin fields itself.
pub(crate) fn metadata_value(store: &Store, meta: &SessionMetadata) -> StoreResult<Value> {
  let mut value = store.session_metadata_value(meta);
  remove_task_goal(&mut value);
  let object = value.as_object_mut().expect("session metadata serializes to an object");
  insert_channel_platform(object, meta);
  show_display_member(&store.config().backends, object);
  Ok(value)
}

/// Adds `channel_platform` to a session row when the session is bound to a chat thread. The first paint's page rows
/// and the refreshed listing both carry it, so a thread row shows its platform badge from the first paint.
fn insert_channel_platform(object: &mut Map<String, Value>, meta: &SessionMetadata) {
  if let Some(platform) = platform_of(meta) {
    object.insert(CHANNEL_PLATFORM.to_string(), Value::String(platform.to_string()));
  }
}

/// Removes `task.goal` from a serialized session.
fn remove_task_goal(value: &mut Value) {
  let object = value.as_object_mut().expect("session metadata serializes to an object");
  if let Some(task) = object.get_mut("task").and_then(Value::as_object_mut) {
    task.remove("goal");
  }
}

/// `dump` with schedule model fields removed and the controller's row fields applied.
pub fn apply_listing_fields(dump: &mut Value, fields: Map<String, Value>) {
  let object = dump.as_object_mut().expect("session metadata serializes to an object");
  for field in SCHEDULE_FIELDS {
    object.remove(field);
  }
  object.insert(SCHEDULE_TASK.to_string(), Value::Null);
  object.extend(fields);
}

pub(crate) fn run_backend(store: &Store, meta: &SessionMetadata) -> StoreResult<Option<String>> {
  Ok(store.run_backend(&meta.id))
}

pub(super) fn display_backend(
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<Option<String>> {
  // Matches displayed_backend_id. The serialized run_backend field remains the
  // thinking_state-only value that the listing reads.
  if meta.profile == TaskProfile::Worker {
    return Ok(Some(store.run_backend(&meta.id).unwrap_or_else(|| meta.backend.clone())));
  }
  Ok(Some(meta.backend.clone()))
}

/// Every input that the rows of one listing render from.
pub(super) fn row_inputs(
  store: &Store,
  rows: &[Arc<SessionMetadata>],
  derived: &DerivedSidebarMap,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  projection: SidebarProjection,
) -> StoreResult<Vec<RowInputs>> {
  rows
    .iter()
    .map(|row| {
      Ok(RowInputs {
        meta: Arc::clone(row),
        derived: derived.get(&row.id).cloned(),
        thinking_since: store
          .busy_since(&row.id)
          .map_or(Value::Null, |value| json!(value.to_str())),
        run_backend: if projection.include_run_backend { run_backend(store, row)? } else { None },
        // Only a worker row renders a display backend. Another row keeps the backend its metadata carries.
        display_backend: if projection.display_backend && row.profile == TaskProfile::Worker {
          display_backend(store, row)?
        } else {
          None
        },
        // A worker whose backend is a configured pool names that pool, so its row reads "pool → member".
        pool: if projection.display_backend
          && row.profile == TaskProfile::Worker
          && store.config().backends.pool(&row.backend).is_some()
        {
          Some(row.backend.clone())
        } else {
          None
        },
        listing: sequence_fields.get(&row.id).cloned(),
      })
    })
    .collect()
}

pub(super) fn apply_sidebar_fields(
  value: &mut Value,
  row: &RowInputs,
  projection: SidebarProjection,
) {
  let object = value.as_object_mut().expect("session metadata serializes to an object");
  let derived = row.derived.as_ref();
  if projection.include_running {
    object.insert(
      HAS_RUNNING_TASKS.to_string(),
      derived.and_then(|entry| entry.get(HAS_RUNNING_TASKS)).cloned().unwrap_or(Value::Bool(false)),
    );
    if let Some(work_state) = derived.and_then(|entry| entry.get(WORK_STATE)) {
      object.insert(WORK_STATE.to_string(), work_state.clone());
    }
  }
  if projection.include_trigger {
    object.insert(
      HAS_PENDING_TRIGGER.to_string(),
      derived
        .and_then(|entry| entry.get(HAS_PENDING_TRIGGER))
        .cloned()
        .unwrap_or(Value::Bool(false)),
    );
    object.insert(
      PENDING_TRIGGER_COUNT.to_string(),
      derived.and_then(|entry| entry.get(PENDING_TRIGGER_COUNT)).cloned().unwrap_or(Value::from(0)),
    );
    object.insert(
      NEXT_TRIGGER_AT.to_string(),
      derived.and_then(|entry| entry.get(NEXT_TRIGGER_AT)).cloned().unwrap_or(Value::Null),
    );
  }
  object.insert(
    HAS_PENDING_PLAN_APPROVAL.to_string(),
    derived
      .and_then(|entry| entry.get(HAS_PENDING_PLAN_APPROVAL))
      .cloned()
      .unwrap_or(Value::Bool(false)),
  );
  if projection.include_waiting {
    insert_status_flags(object, row);
  }
  object.insert(THINKING_SINCE.to_string(), row.thinking_since.clone());
  if projection.include_run_backend {
    object
      .insert(RUN_BACKEND.to_string(), row.run_backend.clone().map_or(Value::Null, Value::String));
  }
  if projection.display_backend
    && row.meta.profile == TaskProfile::Worker
    && let Some(backend) = &row.display_backend
  {
    object.insert("backend".to_string(), Value::String(backend.clone()));
  }
  if let Some(pool) = &row.pool {
    object.insert(POOL.to_string(), Value::String(pool.clone()));
  }
  if let Some(listener) = derived.and_then(|entry| entry.get(LISTENER_FIELD)) {
    object.insert(LISTENER_FIELD.to_string(), listener.clone());
  }
  if let Some(state) = derived.and_then(|entry| entry.get(TASK_STATE)) {
    object.insert(TASK_STATE.to_string(), state.clone());
  }
}

/// The row's status flags. `has_waiting_items` is a boolean on every row: whether the session stores a Waiting on you
/// item that no click answered, false for a row whose overlay has no entry. `keep_improving` is on a marked row alone.
fn insert_status_flags(object: &mut Map<String, Value>, row: &RowInputs) {
  let waiting = row
    .derived
    .as_ref()
    .and_then(|entry| entry.get(HAS_WAITING_ITEMS))
    .cloned()
    .unwrap_or(Value::Bool(false));
  object.insert(HAS_WAITING_ITEMS.to_string(), waiting);
  let marked = row.derived.as_ref().and_then(|entry| entry.get(KEEP_IMPROVING));
  insert_keep_improving(object, marked == Some(&Value::Bool(true)));
}
