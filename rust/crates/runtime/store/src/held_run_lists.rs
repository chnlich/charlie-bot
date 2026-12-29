//! Run listings held in memory while a hold lasts.
//!
//! A dispatch lists its session's run records more than once: the pending inputs, the queued runs, and the claim under
//! the control lock. Each listing reads every run's metadata file. So a dispatch holds its session: while the hold lasts,
//! the session's first listing is kept, and its later listings and run-record reads answer from it. The startup walk
//! holds every session at once, so each listing it takes is kept until the walk ends.
//!
//! Every run-record write of a session runs [`HeldRunLists::write`] after its file lands: the write bumps the session's
//! records generation and puts the record in the kept listing under one lock. A listing keeps its records only when
//! [`HeldRunLists::keep_if`] finds the session held and the generation unchanged under that lock, so a listing whose
//! read began before a write is never kept after it. So every read still returns what the disk holds. A session's
//! listing frees when no hold covers the session, so a dispatch's listing does not outlive the dispatch.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::run_record::{RunRecord, run_sort_key};

/// What a hold covers: every session, or one session.
enum Scope {
  All,
  Session(String),
}

/// One session's holders and the listing they keep, in `(started_at, id)` order.
#[derive(Default)]
struct Session {
  holders: usize,
  list: Option<Arc<Vec<RunRecord>>>,
}

/// The live holds and the sessions they cover.
#[derive(Default)]
struct Held {
  all: usize,
  sessions: HashMap<String, Session>,
}

impl Held {
  /// Whether a live hold covers the session, so that its listing is kept.
  fn covers(&self, session_id: &str) -> bool {
    self.all > 0 || self.sessions.get(session_id).is_some_and(|session| session.holders > 0)
  }

  /// Free the sessions that no hold covers. Only the all-sessions hold keeps a session without a holder.
  fn prune(&mut self) {
    if self.all == 0 {
      self.sessions.retain(|_, session| session.holders > 0);
    }
  }
}

#[derive(Default)]
pub(crate) struct HeldRunLists(Mutex<Held>);

impl HeldRunLists {
  /// Start a hold of every session. It ends when the returned guard drops.
  pub(crate) fn hold_all(&self) -> RunListHold<'_> {
    self.lock().all += 1;
    RunListHold { lists: self, scope: Scope::All }
  }

  /// Start a hold of one session. It ends when the returned guard drops.
  pub(crate) fn hold_session(&self, session_id: &str) -> RunListHold<'_> {
    self.lock().sessions.entry(session_id.to_string()).or_default().holders += 1;
    RunListHold { lists: self, scope: Scope::Session(session_id.to_string()) }
  }

  /// Keep `records` as the session's listing while a hold covers it, when `still_current` holds under the lock.
  pub(crate) fn keep_if(
    &self,
    session_id: &str,
    records: &Arc<Vec<RunRecord>>,
    still_current: impl FnOnce() -> bool,
  ) {
    let mut held = self.lock();
    if held.covers(session_id) && still_current() {
      held.sessions.entry(session_id.to_string()).or_default().list = Some(Arc::clone(records));
    }
  }

  /// The session's held listing, while a hold holds one.
  pub(crate) fn list(&self, session_id: &str) -> Option<Arc<Vec<RunRecord>>> {
    self.lock().sessions.get(session_id)?.list.clone()
  }

  /// Record a run-record write of the session: `bump` advances its records generation, and `record`, the record as its
  /// file now holds it, takes its place in the kept listing, both under the lock that [`Self::keep_if`] checks.
  pub(crate) fn write(&self, session_id: &str, record: RunRecord, bump: impl FnOnce()) {
    let mut held = self.lock();
    bump();
    if let Some(list) = held.sessions.get_mut(session_id).and_then(|session| session.list.as_mut())
    {
      let list = Arc::make_mut(list);
      list.retain(|kept| kept.id != record.id);
      let at = list.partition_point(|kept| run_sort_key(kept) < run_sort_key(&record));
      list.insert(at, record);
    }
  }

  /// Record a change of the session's records that names no record: `bump` as in [`Self::write`], and the listing drops.
  pub(crate) fn drop_list(&self, session_id: &str, bump: impl FnOnce()) {
    let mut held = self.lock();
    bump();
    if let Some(session) = held.sessions.get_mut(session_id) {
      session.list = None;
    }
  }

  fn lock(&self) -> MutexGuard<'_, Held> {
    self.0.lock().expect("held run lists mutex is not poisoned")
  }
}

/// A hold of run listings. Dropping it ends the hold, and the listings it covered free unless another hold covers them.
pub struct RunListHold<'a> {
  lists: &'a HeldRunLists,
  scope: Scope,
}

impl Drop for RunListHold<'_> {
  fn drop(&mut self) {
    let mut held = self.lists.lock();
    match &self.scope {
      Scope::All => held.all -= 1,
      Scope::Session(session_id) => {
        let session = held.sessions.get_mut(session_id).expect("a session hold keeps its session");
        session.holders -= 1;
      }
    }
    held.prune();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_listing_whose_generation_moved_is_not_kept_and_a_write_drops_a_kept_one() {
    let lists = HeldRunLists::default();
    let _hold = lists.hold_session("synthetic");
    let records = Arc::new(Vec::new());
    lists.keep_if("synthetic", &records, || false);
    assert!(
      lists.list("synthetic").is_none(),
      "a listing read before a write is not kept after it"
    );
    lists.keep_if("synthetic", &records, || true);
    assert!(lists.list("synthetic").is_some());
    lists.drop_list("synthetic", || {});
    assert!(
      lists.list("synthetic").is_none(),
      "a change that names no record drops the kept listing"
    );
  }

  #[test]
  fn a_session_hold_keeps_only_its_own_session() {
    let lists = HeldRunLists::default();
    let _hold = lists.hold_session("held");
    let records = Arc::new(Vec::new());
    lists.keep_if("other", &records, || true);
    assert!(lists.list("other").is_none());
    lists.keep_if("held", &records, || true);
    assert!(lists.list("held").is_some());
  }

  #[test]
  fn a_listing_frees_when_no_hold_covers_its_session() {
    let lists = HeldRunLists::default();
    let session = lists.hold_session("synthetic");
    let all = lists.hold_all();
    lists.keep_if("synthetic", &Arc::new(Vec::new()), || true);
    drop(session);
    assert!(lists.list("synthetic").is_some(), "the all-sessions hold still covers the listing");
    drop(all);
    assert!(lists.list("synthetic").is_none());
  }
}
