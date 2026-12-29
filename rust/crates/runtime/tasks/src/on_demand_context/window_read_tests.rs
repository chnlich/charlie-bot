//! The backward window read against the full read. On a log whose timestamps follow the append order both give
//! [`state::window`] the same runs and assistant events. On any other log the append order decides.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Arc;

use charliebot_core::event_types::ASSISTANT;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::run_logs;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{ChatEvent, CompactValue};
use serde_json::{Value, json};

use super::state;
use super::tests::window_over;
use crate::test_fixtures;

const NATIVE: &str = "native";

/// The time `minute` minutes into the synthetic day.
fn at(minute: u32) -> String {
  format!("2026-03-01T{:02}:{:02}:00+00:00", minute / 60, minute % 60)
}

fn assistant(id: &str, minute: u32) -> Value {
  // Multi-byte text, long enough that the lines of one log cross many pages.
  json!({"id": id, "type": "assistant", "timestamp": at(minute), "text": "窗口 ünï ".repeat(400)})
}

fn input(id: &str, minute: u32) -> Value {
  json!({"id": id, "type": "user", "timestamp": at(minute)})
}

fn boundary(minute: u32) -> Value {
  json!({"id": "cut", "type": "context_compacted", "timestamp": at(minute)})
}

fn run(id: &str, minute: u32, input_id: &str) -> RunRecord {
  serde_json::from_value(json!({
    "id": id, "session_id": "s", "kind": "manager_turn", "native_session_id": NATIVE,
    "input_event_ids": [input_id], "started_at": at(minute),
  }))
  .unwrap()
}

struct Log {
  _home: tempfile::TempDir,
  features: Arc<FeatureContext>,
  session: String,
}

impl Log {
  async fn new(events: &[Value]) -> Self {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        Ok(())
      },
    );
    let session =
      test_fixtures::manager_session(&features, "reader", "fable", None, "claude-reader")
        .await
        .id
        .to_string();
    let log = Self { _home: home, features, session };
    let path = log.features.store.chat_events_path(&log.session);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
    log.append(events);
    log
  }

  fn append(&self, events: &[Value]) {
    let path = self.features.store.chat_events_path(&self.session);
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    for event in events {
      writeln!(file, "{event}").unwrap();
    }
  }

  /// The backward read, with `during` called at each event it keeps.
  fn read_back(
    &self,
    native: Option<u32>,
    runs: &[RunRecord],
    mut during: impl FnMut(),
  ) -> (Vec<ChatEvent>, bool) {
    let started = native.map(|minute| UtcDateTime::parse(&at(minute)).unwrap());
    let read = self
      .features
      .store
      .load_window_facts_sync(
        &self.session,
        &state::WINDOW_TYPES,
        state::first_window_input(started, Some(NATIVE), runs).as_deref(),
        None,
        |event| {
          during();
          state::is_boundary(event)
        },
      )
      .unwrap();
    (read.events, read.from_window_start)
  }

  fn full(&self) -> Vec<ChatEvent> {
    let history = self.features.store.load_all_facts_view_sync(&self.session).unwrap();
    history.iter().cloned().collect()
  }

  /// The full read's window.
  fn full_window(&self, native: Option<u32>, runs: &[RunRecord]) -> (Vec<String>, Vec<String>) {
    window_of(&(self.full(), false), native, runs)
  }

  /// Assert that both reads give one window, and return the ids of its assistant events and of the backward read.
  fn compare(&self, native: Option<u32>, runs: &[RunRecord]) -> (Vec<String>, Vec<String>) {
    let back = self.read_back(native, runs, || {});
    let window = window_of(&back, native, runs);
    assert_eq!(window, self.full_window(native, runs));
    (window.0, back.0.iter().map(id_of).collect())
  }
}

fn id_of(event: &ChatEvent) -> String {
  event.get("id").and_then(CompactValue::as_str).unwrap().to_string()
}

/// The ids of the window's assistant events and of its runs.
fn window_of(
  (history, from_window_start): &(Vec<ChatEvent>, bool),
  native: Option<u32>,
  runs: &[RunRecord],
) -> (Vec<String>, Vec<String>) {
  let started = native.map(|minute| UtcDateTime::parse(&at(minute)).unwrap());
  let boundary = history.iter().rposition(state::is_boundary);
  let boundary_at = boundary.map(|index| state::event_time(&history[index]).unwrap().unwrap());
  let window = state::window(boundary_at, *from_window_start, started, Some(NATIVE), runs.to_vec());
  let events = history[boundary.map_or(0, |index| index + 1)..]
    .iter()
    .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(ASSISTANT))
    .filter(|event| {
      let at = state::event_time(event).unwrap();
      window.cutoff.is_none_or(|cutoff| at.is_none_or(|at| at >= cutoff))
    })
    .map(id_of)
    .collect();
  (events, window.runs.into_iter().map(|run| run.id).collect())
}

/// A session with an old turn, then the native session's first turn at minute 100, in timestamp order.
fn native_session(tail: &[Value]) -> Vec<Value> {
  let mut events = vec![assistant("old", 10), input("in-old", 20), assistant("old-2", 21)];
  events.extend([input("in-1", 99), assistant("first", 101)]);
  events.push(
    json!({"id": "ack", "type": "input_delivered", "timestamp": at(101), "input_event_id": "in-1"}),
  );
  events.push(input("in-2", 114));
  events.extend(tail.to_vec());
  events
}

#[tokio::test]
async fn the_walk_stops_at_the_latest_boundary() {
  let runs = [run("r1", 100, "in-1")];
  let near = native_session(&[boundary(110), assistant("after", 111)]);
  let (window, read) = Log::new(&near).await.compare(Some(100), &runs);
  assert_eq!(window, ["after"]);
  assert_eq!(read, ["cut", "after"]);

  let mut far = vec![assistant("before", 5), boundary(6)];
  far.extend((0..40).map(|index| assistant(&format!("a{index}"), 100 + index)));
  // One line larger than any read block.
  let mut huge = assistant("huge", 150);
  huge["text"] = json!("é".repeat(2_000_000));
  far.push(huge);
  let (window, read) = Log::new(&far).await.compare(Some(100), &runs);
  assert_eq!(window.len(), 41);
  assert_eq!(read.first().map(String::as_str), Some("cut"));
}

#[tokio::test]
async fn without_a_boundary_the_walk_stops_at_the_first_input_of_the_window() {
  let events = native_session(&[assistant("last", 120)]);
  let log = Log::new(&events).await;
  // The delivery record names the input and does not stop the walk.
  let runs = [run("r1", 100, "in-1"), run("r2", 115, "in-2")];
  let (window, read) = log.compare(Some(100), &runs);
  assert_eq!(window, ["first", "last"]);
  assert_eq!(read, ["first", "last"]);

  // No window start: an input that the log does not hold, no run, or no native session start.
  for (native, runs) in
    [(Some(100), vec![run("r1", 100, "gone")]), (Some(100), vec![]), (None, runs.to_vec())]
  {
    let (_, read) = log.compare(native, &runs);
    assert_eq!(read, ["old", "old-2", "first", "last"]);
  }
}

#[tokio::test]
async fn the_walk_goes_on_into_archives() {
  let mut events = native_session(&[assistant("last", 120)]);
  events.insert(0, boundary(1));
  let log = Log::new(&events).await;
  let cutoff = UtcDateTime::parse(&at(101)).unwrap();
  log.features.store.archive_events_before(&log.session, cutoff).await.unwrap().unwrap();
  let runs = [run("r1", 100, "in-1")];
  let (window, _) = log.compare(Some(100), &runs);
  assert_eq!(window, ["first", "last"]);
  let (_, read) = log.compare(None, &runs);
  assert_eq!(read.first().map(String::as_str), Some("cut"));
}

#[tokio::test]
async fn a_log_that_grows_during_the_read_is_read_as_it_was() {
  let log = Log::new(&native_session(&[assistant("last", 120)])).await;
  let runs = [run("r1", 100, "in-1")];
  let before = log.full_window(Some(100), &runs);
  let mut grown = false;
  let back = log.read_back(Some(100), &runs, || {
    if !std::mem::replace(&mut grown, true) {
      log.append(&[boundary(130), assistant("grown", 131)]);
    }
  });
  assert!(grown);
  assert_eq!(window_of(&back, Some(100), &runs), before);
}

#[tokio::test]
async fn every_boundary_kind_starts_the_window_in_both_reads() {
  let kinds = [
    json!({"type": "context_compacted"}),
    json!({"type": "resume_context_dropped"}),
    json!({"type": "backend_switched"}),
    json!({"type": "quota_failover"}),
    json!({"type": "system", "subtype": "compact_boundary"}),
  ];
  for mut cut in kinds {
    cut["id"] = json!("cut");
    cut["timestamp"] = json!(at(110));
    let events = native_session(&[assistant("before", 105), cut, assistant("after", 111)]);
    let (window, read) = Log::new(&events).await.compare(Some(100), &[run("r1", 100, "in-1")]);
    assert_eq!(window, ["after"]);
    assert_eq!(read, ["cut", "after"]);
  }
}

fn without_timestamp(mut event: Value) -> Value {
  event.as_object_mut().unwrap().remove("timestamp");
  event
}

/// The window's assistant events from the backward read.
fn contract_window(log: &Log, runs: &[RunRecord]) -> Vec<String> {
  window_of(&log.read_back(Some(100), runs, || {}), Some(100), runs).0
}

/// The log's order decides the window, so an event before the first input stays out whatever its stamp says. The full
/// read places it by its stamp and counts it.
#[tokio::test]
async fn an_event_before_the_first_input_is_out_whatever_its_timestamp() {
  let runs = [run("r1", 100, "in-1")];
  for earlier in [
    assistant("earlier", 140),
    assistant("earlier", 100),
    without_timestamp(assistant("earlier", 0)),
  ] {
    let log = Log::new(&[earlier, input("in-1", 99), assistant("first", 101)]).await;
    assert_eq!(log.full_window(Some(100), &runs).0, ["earlier", "first"]);
    assert_eq!(contract_window(&log, &runs), ["first"]);
  }
  // The first input's own stamp does not decide either: one stamped after its run's start still starts the window.
  let log =
    Log::new(&[assistant("earlier", 140), input("in-1", 120), assistant("first", 101)]).await;
  assert_eq!(contract_window(&log, &runs), ["first"]);
}

#[tokio::test]
async fn an_event_after_the_window_start_is_in_whatever_its_timestamp() {
  let runs = [run("r1", 100, "in-1")];
  let log = Log::new(&[input("in-1", 99), assistant("first", 101), assistant("replayed", 1)]).await;
  assert_eq!(contract_window(&log, &runs), ["first", "replayed"]);

  // A boundary stamped after the native start but appended before the first input belongs to an earlier window.
  let log = Log::new(&[boundary(110), input("in-1", 99), assistant("read", 101)]).await;
  assert_eq!(contract_window(&log, &runs), ["read"]);

  // A compaction inside the conversation starts the window at its place, also for reads before a later run's start.
  let runs = [run("r1", 100, "in-1"), run("r2", 120, "in-2")];
  let log =
    Log::new(&[input("in-1", 99), boundary(110), assistant("compacted", 111), input("in-2", 119)])
      .await;
  assert_eq!(contract_window(&log, &runs), ["compacted"]);

  // Without a native start the boundary alone starts the window.
  let log = Log::new(&[boundary(110), assistant("replayed", 1)]).await;
  assert_eq!(contract_window(&log, &[]), ["replayed"]);
  assert_eq!(window_of(&log.read_back(None, &[], || {}), None, &[]).0, ["replayed"]);
}

/// The log compaction stores a log as `<name>.zst`, and both reads take it from there.
#[tokio::test]
async fn a_compressed_log_is_read_like_a_plain_one() {
  let log = Log::new(&native_session(&[assistant("last", 120)])).await;
  let plain = log.features.store.chat_events_path(&log.session);
  let packed = zstd::stream::encode_all(fs::read(&plain).unwrap().as_slice(), 3).unwrap();
  fs::write(run_logs::compressed_path(&plain), packed).unwrap();
  fs::remove_file(plain).unwrap();
  let (window, _) = log.compare(Some(100), &[run("r1", 100, "in-1")]);
  assert_eq!(window, ["first", "last"]);
}

#[tokio::test]
async fn an_error_before_the_window_start_does_not_reach_the_read() {
  let runs = [run("r1", 100, "in-1")];
  let log = Log::new(&[
    without_timestamp(boundary(0)),
    assistant("earlier", 10),
    input("in-1", 99),
    assistant("first", 101),
  ])
  .await;
  let full = log.full();
  let full: Vec<&ChatEvent> = full.iter().collect();
  let started = UtcDateTime::parse(&at(100)).unwrap();
  assert!(window_over(&full, false, Some(started), Some(NATIVE), runs.to_vec()).is_err());
  assert_eq!(contract_window(&log, &runs), ["first"]);
}
