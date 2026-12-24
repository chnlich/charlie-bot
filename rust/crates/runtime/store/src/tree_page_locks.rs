//! One lock per tree parent: concurrent pages of one parent share one row computation, and a page of
//! another parent never waits for it.
//!
//! A request takes a ticket when it arrives, and a computation takes one when it starts. A request that waited for the
//! lock takes the rows of a computation of the same page that started after the request arrived: that computation read
//! every input after the request asked, so its rows are no older than rows the request would compute. A request that
//! arrived while a computation was running cannot take that one's rows, so the next computation serves all such
//! requests together.
//!
//! The switch `USE_TREE_PAGE_SHARING` turns the sharing off, and each waiting request then computes its own rows
//! unless the store's page memo holds them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use charliebot_core::env_switch;

use crate::metadata::UtcDateTime;
use crate::task_tree_state::TaskTreeRow;

/// The environment switch for sharing a computation with the requests that waited for it.
const USE_TREE_PAGE_SHARING: &str = "USE_TREE_PAGE_SHARING";

/// The switch, read once per process.
fn sharing_enabled() -> bool {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  *ENABLED.get_or_init(|| env_switch::on_unless_off(USE_TREE_PAGE_SHARING))
}

/// What names one page of a parent, besides the index build.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PageShape {
  pub(crate) include_archived: bool,
  pub(crate) after: Option<(UtcDateTime, String)>,
  pub(crate) limit: usize,
}

/// One computed page kept for the requests that are waiting for it.
struct Shared {
  shape: PageShape,
  build_id: u64,
  started: u64,
  rows: Arc<Vec<TaskTreeRow>>,
  has_more: bool,
}

#[derive(Default)]
struct ParentPages {
  computing: Mutex<Vec<Shared>>,
  waiting: AtomicUsize,
}

/// The locks, keyed by the page's parent; `None` is the root page. An entry lives as long as the store, so
/// the map holds at most one per session. Its pages free when no request waits for them.
#[derive(Default)]
pub(crate) struct TreePageLocks {
  parents: Mutex<HashMap<Option<String>, Arc<ParentPages>>>,
  tickets: AtomicU64,
}

/// A request's place in line for one parent's lock.
pub(crate) struct Arrival<'a> {
  locks: &'a TreePageLocks,
  parent: Arc<ParentPages>,
  ticket: u64,
}

/// The parent's lock, held by one request.
pub(crate) struct Turn<'a> {
  locks: &'a TreePageLocks,
  parent: &'a ParentPages,
  pages: MutexGuard<'a, Vec<Shared>>,
  arrived: u64,
}

impl TreePageLocks {
  /// Join the line for `parent_id`'s lock.
  pub(crate) fn arrive(&self, parent_id: Option<&str>) -> Arrival<'_> {
    let parent = {
      let mut parents = self.parents.lock().expect("tree page locks mutex is not poisoned");
      Arc::clone(parents.entry(parent_id.map(str::to_string)).or_default())
    };
    parent.waiting.fetch_add(1, Ordering::SeqCst);
    Arrival { locks: self, parent, ticket: self.tick() }
  }

  fn tick(&self) -> u64 {
    self.tickets.fetch_add(1, Ordering::SeqCst)
  }

  /// How many requests wait for `parent_id`'s lock, for a test that lines requests up.
  #[cfg(test)]
  pub(crate) fn waiting(&self, parent_id: Option<&str>) -> usize {
    let parents = self.parents.lock().expect("tree page locks mutex is not poisoned");
    parents
      .get(&parent_id.map(str::to_string))
      .map_or(0, |parent| parent.waiting.load(Ordering::SeqCst))
  }
}

impl Arrival<'_> {
  /// Wait for the parent's lock.
  pub(crate) fn wait(&self) -> Turn<'_> {
    let pages = self.parent.computing.lock().expect("tree page lock is not poisoned");
    self.parent.waiting.fetch_sub(1, Ordering::SeqCst);
    Turn { locks: self.locks, parent: &self.parent, pages, arrived: self.ticket }
  }
}

impl Turn<'_> {
  /// The rows of `shape` that a computation started after this request arrived, over an index build no older than
  /// `build_id`.
  pub(crate) fn shared(
    &mut self,
    shape: &PageShape,
    build_id: u64,
  ) -> Option<(Arc<Vec<TaskTreeRow>>, bool)> {
    let arrived = self.arrived;
    let found = self
      .pages
      .iter()
      .find(|page| page.shape == *shape && page.started > arrived && page.build_id >= build_id)
      .map(|page| (Arc::clone(&page.rows), page.has_more));
    self.free_if_unwanted();
    found
  }

  /// The ticket of a computation that starts now.
  pub(crate) fn start(&self) -> u64 {
    self.locks.tick()
  }

  /// Keep the rows for the requests still waiting.
  pub(crate) fn publish(
    mut self,
    shape: PageShape,
    build_id: u64,
    started: u64,
    rows: Arc<Vec<TaskTreeRow>>,
    has_more: bool,
  ) {
    if sharing_enabled() {
      self.pages.retain(|page| page.shape != shape);
      self.pages.push(Shared { shape, build_id, started, rows, has_more });
    }
    self.free_if_unwanted();
  }

  fn free_if_unwanted(&mut self) {
    if self.parent.waiting.load(Ordering::SeqCst) == 0 {
      self.pages.clear();
    }
  }
}
