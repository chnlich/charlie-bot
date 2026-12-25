//! The single-flight of a sidebar probe: concurrent reads that want the same session's probe run it once.
//!
//! A reader joins a running probe only when both saw the same probe inputs: the signature of the files the probe
//! reads, and the count of dirty marks on the session. So the shared result reflects every change the reader saw. A
//! running verdict also rests on a live process, which no file records, so a waiter never takes one and probes itself.
//! It does the same when the leader failed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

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

/// How one `shared` call ended in the flight, for the slow-request line's slowest row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FlightTiming {
  /// `true` when this call ran the probe as the flight's leader, `false` when it joined a flight another call
  /// led. A caller that joined a flight whose verdict it could not reuse probed again itself and still reports
  /// `led: false`; its `waited` covers only the join. With `USE_SHARED_SIDEBAR_PROBES` off every call probes
  /// alone and reports `led: true`.
  pub led: bool,
  /// Wall time the call waited on the flight's result. A leader waits none.
  pub waited: Duration,
}

/// The answer of one `shared` call: the probe's result and how the call ended in the flight.
pub(crate) struct SharedProbe {
  /// The session probe's snapshot, or the error it returned.
  pub result: StoreResult<Map<String, Value>>,
  /// Whether this call led the flight or waited on another's, and how long it waited.
  pub timing: FlightTiming,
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
  ) -> SharedProbe {
    let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((seen, flight)) = running.get(&key)
      && *seen == inputs
    {
      let flight = Arc::clone(flight);
      drop(running);
      let wait_started = Instant::now();
      let result = flight.result.lock().unwrap_or_else(PoisonError::into_inner);
      let result = flight
        .done
        .wait_while(result, |result| result.is_none())
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .flatten();
      let timing = FlightTiming { led: false, waited: wait_started.elapsed() };
      return match result {
        Some(snapshot) if !judged_running(&snapshot) => {
          SharedProbe { result: Ok(snapshot), timing }
        }
        _ => SharedProbe { result: probe(), timing },
      };
    }
    let flight = Arc::new(Flight::default());
    running.insert(key.clone(), (inputs, Arc::clone(&flight)));
    drop(running);
    let mut leader = Leader { flights: self, key, flight, result: None };
    let result = probe();
    if let Ok(snapshot) = &result {
      leader.result = Some(snapshot.clone());
    }
    SharedProbe { result, timing: FlightTiming { led: true, waited: Duration::ZERO } }
  }
}

fn judged_running(snapshot: &Map<String, Value>) -> bool {
  snapshot.get(TASK_TREE_ACTIVITY).and_then(|activity| activity.get(1)).and_then(Value::as_str)
    == Some("running")
}

/// The session's probe: `probe`'s result, or that of a probe already running over the same inputs, with how
/// the call ended in the flight.
pub(crate) fn shared(
  store: &Store,
  session_id: &str,
  signature: &[Value],
  probe: impl FnOnce() -> StoreResult<Map<String, Value>>,
) -> SharedProbe {
  if !env_switch::on_unless_off(USE_SHARED_SIDEBAR_PROBES) {
    return SharedProbe {
      result: probe(),
      timing: FlightTiming { led: true, waited: Duration::ZERO },
    };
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

  /// Run a leader held open while a second reader with `waiter_marks` arrives. Returns the probes run and
  /// each reader's flight timing, the leader's first.
  fn probes_of_two_readers(
    waiter_marks: u64,
    work_state: &str,
  ) -> (usize, FlightTiming, FlightTiming) {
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
      let leader = leader.join().unwrap();
      let waiter = waiter.join().unwrap();
      assert_eq!(leader.result.unwrap(), waiter.result.unwrap());
      (probes.load(Ordering::SeqCst), leader.timing, waiter.timing)
    })
  }

  #[test]
  fn concurrent_readers_of_one_history_compute_one_probe() {
    let (probes, leader, waiter) = probes_of_two_readers(0, "idle");
    assert_eq!(probes, 1);
    assert!(leader.led && leader.waited.is_zero(), "{leader:?}");
    assert!(!waiter.led && !waiter.waited.is_zero(), "{waiter:?}");
  }

  #[test]
  fn a_reader_that_saw_a_newer_mark_or_a_running_verdict_probes_itself() {
    let (probes, leader, waiter) = probes_of_two_readers(1, "idle");
    assert_eq!(probes, 2);
    // Other inputs never join: the second reader leads a flight of its own.
    assert!(leader.led && leader.waited.is_zero(), "{leader:?}");
    assert!(waiter.led && waiter.waited.is_zero(), "{waiter:?}");

    let (probes, leader, waiter) = probes_of_two_readers(0, "running");
    assert_eq!(probes, 2);
    // Same inputs: the second reader waits on the flight, cannot reuse a running verdict, and probes again.
    assert!(leader.led && leader.waited.is_zero(), "{leader:?}");
    assert!(!waiter.led && !waiter.waited.is_zero(), "{waiter:?}");
  }
}
