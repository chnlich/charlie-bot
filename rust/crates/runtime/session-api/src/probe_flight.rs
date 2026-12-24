//! The single-flight of a sidebar probe: concurrent reads that want the same session's probe run it once.
//!
//! A reader joins a running probe only when both saw the same probe inputs: the signature of the files the probe
//! reads, and the count of dirty marks on the session. So the shared result reflects every change the reader saw. A
//! running verdict also rests on a live process, which no file records, so a waiter never takes one and probes itself.
//! It does the same when the leader failed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};

use charliebot_core::env_switch;
use charliebot_store::sidebar_state::TASK_TREE_ACTIVITY;
use charliebot_store::{Store, StoreResult};
use serde_json::{Map, Value};

/// Unset means on; `0` or `false` makes every reader run its own probe.
const USE_SHARED_SIDEBAR_PROBES: &str = "USE_SHARED_SIDEBAR_PROBES";

static FLIGHTS: LazyLock<Flights> = LazyLock::new(Flights::default);

/// The inputs one probe read.
#[derive(Clone, PartialEq)]
struct Inputs {
  signature: Vec<Value>,
  marks: u64,
}

#[derive(Default)]
struct Flight {
  /// `None` while the leader runs; then its result, or `Some(None)` when it failed.
  result: Mutex<Option<Option<Map<String, Value>>>>,
  done: Condvar,
}

#[derive(Default)]
struct Flights {
  running: Mutex<HashMap<PathBuf, (Inputs, Arc<Flight>)>>,
}

/// Ends the leader's flight on a return or an unwind, and wakes its waiters.
struct Leader<'a> {
  flights: &'a Flights,
  key: PathBuf,
  flight: Arc<Flight>,
  result: Option<Map<String, Value>>,
}

impl Drop for Leader<'_> {
  fn drop(&mut self) {
    let mut running = self.flights.running.lock().unwrap_or_else(PoisonError::into_inner);
    if running.get(&self.key).is_some_and(|(_, flight)| Arc::ptr_eq(flight, &self.flight)) {
      running.remove(&self.key);
    }
    drop(running);
    *self.flight.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(self.result.take());
    self.flight.done.notify_all();
  }
}

impl Flights {
  fn run(
    &self,
    key: PathBuf,
    inputs: Inputs,
    probe: impl FnOnce() -> StoreResult<Map<String, Value>>,
  ) -> StoreResult<Map<String, Value>> {
    let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((seen, flight)) = running.get(&key)
      && *seen == inputs
    {
      let flight = Arc::clone(flight);
      drop(running);
      let result = flight.result.lock().unwrap_or_else(PoisonError::into_inner);
      let result = flight
        .done
        .wait_while(result, |result| result.is_none())
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .flatten();
      return match result {
        Some(snapshot) if !judged_running(&snapshot) => Ok(snapshot),
        _ => probe(),
      };
    }
    let flight = Arc::new(Flight::default());
    running.insert(key.clone(), (inputs, Arc::clone(&flight)));
    drop(running);
    let mut leader = Leader { flights: self, key, flight, result: None };
    let snapshot = probe()?;
    leader.result = Some(snapshot.clone());
    Ok(snapshot)
  }
}

fn judged_running(snapshot: &Map<String, Value>) -> bool {
  snapshot.get(TASK_TREE_ACTIVITY).and_then(|activity| activity.get(1)).and_then(Value::as_str)
    == Some("running")
}

/// The session's probe: `probe`'s result, or that of a probe already running over the same inputs.
pub(crate) fn shared(
  store: &Store,
  session_id: &str,
  signature: &[Value],
  probe: impl FnOnce() -> StoreResult<Map<String, Value>>,
) -> StoreResult<Map<String, Value>> {
  if !env_switch::on_unless_off(USE_SHARED_SIDEBAR_PROBES) {
    return probe();
  }
  let inputs = Inputs {
    signature: signature.to_vec(),
    marks: charliebot_store::sidebar_state::mark_count(session_id),
  };
  FLIGHTS.run(store.session_dir(session_id), inputs, probe)
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::mpsc;
  use std::thread;
  use std::time::Duration;

  use serde_json::json;

  use super::*;

  /// Run a leader held open while a second reader with `waiter_marks` arrives. Returns the probes run.
  fn probes_of_two_readers(waiter_marks: u64, work_state: &str) -> usize {
    let flights = &Flights::default();
    let probes = &AtomicUsize::new(0);
    let probe = move || {
      probes.fetch_add(1, Ordering::SeqCst);
      let mut snapshot = Map::new();
      snapshot.insert(TASK_TREE_ACTIVITY.to_string(), json!([false, work_state]));
      Ok(snapshot)
    };
    let inputs = move |marks| Inputs { signature: vec![json!(1)], marks };
    let (started, leader_started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    thread::scope(|scope| {
      // The leader's thread owns the receiver, which no two threads can share.
      let leader = scope.spawn(move || {
        flights.run(PathBuf::from("s"), inputs(0), move || {
          started.send(()).unwrap();
          released.recv().unwrap();
          probe()
        })
      });
      leader_started.recv().unwrap();
      let waiter = scope.spawn(|| flights.run(PathBuf::from("s"), inputs(waiter_marks), probe));
      // The leader's entry and the waiter each hold the flight; a reader of other inputs replaces the entry.
      while !waiter.is_finished() {
        let waiting = flights
          .running
          .lock()
          .unwrap()
          .get(&PathBuf::from("s"))
          .is_some_and(|(_, flight)| Arc::strong_count(flight) >= 3);
        if waiting {
          break;
        }
        thread::sleep(Duration::from_millis(1));
      }
      release.send(()).unwrap();
      assert_eq!(leader.join().unwrap().unwrap(), waiter.join().unwrap().unwrap());
    });
    probes.load(Ordering::SeqCst)
  }

  #[test]
  fn concurrent_readers_of_one_history_compute_one_probe() {
    assert_eq!(probes_of_two_readers(0, "idle"), 1);
  }

  #[test]
  fn a_reader_that_saw_a_newer_mark_or_a_running_verdict_probes_itself() {
    assert_eq!(probes_of_two_readers(1, "idle"), 2);
    assert_eq!(probes_of_two_readers(0, "running"), 2);
  }
}
