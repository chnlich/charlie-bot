//! The single-flight of a live log's fact scan: one scan of a session's log runs at a time, and a reader that finds a scan
//! of the same log in flight waits for it and takes its result, so the log is read once for both readers.
//!
//! A reader whose history differs from the running scan's waits for the scan to end and then scans its own history, so a
//! result never answers a different history. The history is compared by the live log's identity (inode, size and
//! modification time), the archive offset, and each archive file's name, size and modification time. The archive's
//! contents are not compared. A scan that
//! yields no result, or fails, or unwinds, ends its flight with no result, and each waiter then scans its own log.
//!
//! This flight is keyed by session and hands its result over. The tree-index flight in `tree_index_flight_state` is one
//! flag for one build, and its waiters re-read the cache instead.
//!
//! Lock order: the map's mutex is held only to find or insert a session's entry. A flight's mutex is held only for its
//! state and the condition variable's wait. Neither is held across a scan, so a reader may wait here while it holds the
//! session's event-cache entry, as `scan_cold_snapshot` does. A scan takes no event-cache entry.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::StoreResult;
use crate::event_types::FileIdentity;
use crate::fact_checkpoint::ArchiveMark;
use crate::scanned_facts::{FoldBooking, ScannedLiveFacts};

/// The history a scan reads: the live log's identity, the archive offset it folds, and the archive files it folds. Two
/// scans read the same history only when all three agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScanTarget {
  pub(crate) identity: FileIdentity,
  pub(crate) archived: usize,
  pub(crate) archive_marks: Vec<ArchiveMark>,
}

/// Runs in a leader before its scan, so a test can hold the scan open while another reader joins it.
#[cfg(test)]
type LeaderHook = Arc<dyn Fn() + Send + Sync>;

impl ScannedLiveFacts {
  /// The result a reader takes when it joins a scan: the same facts and checkpoint state, with no bytes read and nothing
  /// booked, since the scan did both.
  fn joined(&self) -> Self {
    Self {
      identity: self.identity,
      archived: self.archived,
      covered: self.covered,
      facts: Arc::clone(&self.facts),
      runs: Arc::clone(&self.runs),
      prompt_changes: self.prompt_changes.clone(),
      read_bytes: 0,
      checkpoint_bytes: 0,
      booking: FoldBooking::Joined,
      checkpoint_written: self.checkpoint_written,
    }
  }
}

/// The store's scans in flight, by session: at most one entry per session.
#[derive(Default)]
pub(crate) struct ScanFlights {
  flights: Mutex<HashMap<String, Arc<Flight>>>,
  /// Runs in each leader before its scan.
  #[cfg(test)]
  pub(crate) leader_hook: Mutex<Option<LeaderHook>>,
  /// The scans that led, since the store opened.
  #[cfg(test)]
  pub(crate) leaders: AtomicUsize,
  /// The readers that found a scan in flight, since the store opened. A reader counts before it waits.
  #[cfg(test)]
  pub(crate) readers_found_flight: AtomicUsize,
}

/// One scan in flight: the history it reads, and its state.
struct Flight {
  target: ScanTarget,
  state: Mutex<FlightState>,
  done: Condvar,
}

enum FlightState {
  Running,
  /// The leader's scan has ended. The result is a joined copy, or nothing when the scan yielded none.
  Finished(Option<ScannedLiveFacts>),
}

/// The leader's claim on a session's scan. Dropping it, on a return or an unwind, ends the flight and wakes its waiters.
struct Leader<'a> {
  flights: &'a ScanFlights,
  session_id: &'a str,
  flight: Arc<Flight>,
  result: Option<ScannedLiveFacts>,
}

impl Drop for Leader<'_> {
  fn drop(&mut self) {
    self.flights.end(self.session_id, &self.flight, self.result.take());
  }
}

impl Flight {
  fn new(target: ScanTarget) -> Self {
    Self { target, state: Mutex::new(FlightState::Running), done: Condvar::new() }
  }

  /// The flight's state. Its mutex guards that state alone, so a poisoned lock still reads it correctly.
  fn lock_state(&self) -> MutexGuard<'_, FlightState> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Wait until the scan ends. A reader whose history is the scan's takes a copy of its result. Any other reader, or one
  /// given no result, takes none and scans its own log.
  fn wait_for(&self, target: &ScanTarget) -> Option<ScannedLiveFacts> {
    let mut state = self.lock_state();
    while matches!(*state, FlightState::Running) {
      state = self.done.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
    match &*state {
      FlightState::Finished(Some(scan)) if self.target == *target => Some(scan.joined()),
      _ => None,
    }
  }
}

impl ScanFlights {
  fn lock_flights(&self) -> MutexGuard<'_, HashMap<String, Arc<Flight>>> {
    self.flights.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Run `scan` for `session_id` as its leader, unless a scan of that session is in flight. A reader that finds one
  /// waits for it: it takes the result when the history matches, and otherwise scans its own history once that scan
  /// ends.
  pub(crate) fn run(
    &self,
    session_id: &str,
    target: ScanTarget,
    scan: impl FnOnce() -> StoreResult<Option<ScannedLiveFacts>>,
  ) -> StoreResult<Option<ScannedLiveFacts>> {
    let running = {
      let mut flights = self.lock_flights();
      match flights.get(session_id) {
        Some(running) => Arc::clone(running),
        None => {
          let flight = Arc::new(Flight::new(target));
          flights.insert(session_id.to_owned(), Arc::clone(&flight));
          drop(flights);
          return self.lead(session_id, flight, scan);
        }
      }
    };
    #[cfg(test)]
    self.readers_found_flight.fetch_add(1, Ordering::AcqRel);
    match running.wait_for(&target) {
      Some(joined) => Ok(Some(joined)),
      None => self.run(session_id, target, scan),
    }
  }

  fn lead(
    &self,
    session_id: &str,
    flight: Arc<Flight>,
    scan: impl FnOnce() -> StoreResult<Option<ScannedLiveFacts>>,
  ) -> StoreResult<Option<ScannedLiveFacts>> {
    let mut leader = Leader { flights: self, session_id, flight, result: None };
    #[cfg(test)]
    {
      self.leaders.fetch_add(1, Ordering::AcqRel);
      let hook = self.leader_hook.lock().unwrap_or_else(PoisonError::into_inner).clone();
      if let Some(hook) = hook {
        hook();
      }
    }
    let result = scan();
    leader.result = match &result {
      Ok(Some(scanned)) => Some(scanned.joined()),
      Ok(None) | Err(_) => None,
    };
    drop(leader);
    result
  }

  /// Remove the session's entry, then publish the result to the flight's waiters. The entry goes first, so a reader that
  /// arrives after the scan ended leads its own scan rather than finding a finished flight.
  fn end(&self, session_id: &str, flight: &Flight, result: Option<ScannedLiveFacts>) {
    self.lock_flights().remove(session_id);
    *flight.lock_state() = FlightState::Finished(result);
    flight.done.notify_all();
  }
}
