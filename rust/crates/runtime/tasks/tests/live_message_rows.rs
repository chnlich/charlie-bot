//! The live writer's message rows against the files: after each step of a seeded random history, the rows
//! the live passes stored equal the rows the files derive, and the waiting rows no run holds equal what
//! `all_pending_inputs` answers.

mod dispatch_support;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_core::fsutil::{skip_merge_wait, wait_for_background_syncs};
use charliebot_store::control_events::build_control_event;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::test_doubles::InertHooks;
use charliebot_store::write_faults::{enable_database_authority, hold_append_syncs};
use charliebot_store::{CompactValue, EmptyRuntimeEventHooks, Store, StoreHooks};
use dispatch_support::{Harness, new_run};
use serde_json::{Value, json};

struct Rng(u64);

impl Rng {
  fn below(&mut self, bound: usize) -> usize {
    self.0 ^= self.0 << 13;
    self.0 ^= self.0 >> 7;
    self.0 ^= self.0 << 17;
    (self.0 % bound as u64) as usize
  }

  fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
    if items.is_empty() { None } else { Some(&items[self.below(items.len())]) }
  }
}

/// A second store over the harness's home, which holds no fold: its facts come from the checkpoint.
fn fresh_store(harness: &Harness) -> Store {
  Store::new(
    harness.store.config().clone(),
    harness.registry.metadata_slots(),
    StoreHooks {
      account_labels: Some(Arc::new(InertHooks)),
      anchor_reconciler: Some(harness.hooks.clone()),
      sequence_listing: Some(Arc::new(InertHooks)),
      sequence_archive: Some(Arc::new(InertHooks)),
      sequence_binding_mover: Some(Arc::new(InertHooks)),
      runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
    },
  )
  .expect("a second store opens")
}

struct History {
  harness: Harness,
  session: String,
  rng: Rng,
  /// The inputs appended so far, as appended.
  inputs: Vec<Value>,
  runs: Vec<String>,
  next: usize,
  /// Set once an input was returned: `all_pending_inputs` lists such an input last, while its row keeps
  /// its first place, so from then on only the members compare.
  returned: bool,
}

impl History {
  async fn new(seed: u64) -> Self {
    let harness = Harness::new();
    let session = harness.create_task("root", None, TaskProfile::Manager, "synthetic").await.id;
    Self {
      harness,
      session,
      rng: Rng(seed),
      inputs: Vec::new(),
      runs: Vec::new(),
      next: 0,
      returned: false,
    }
  }

  fn fresh_id(&mut self, kind: &str) -> String {
    self.next += 1;
    format!("{kind}-{}", self.next)
  }

  async fn append(&self, event: Value) {
    let _ = self.harness.store.append_chat_event(&self.session, event).await;
  }

  async fn control(&self, event_type: &str, fields: Vec<(&str, Value)>) {
    let guard = self.harness.store.control_lock().await;
    let event = build_control_event(
      event_type,
      "system",
      &self.session,
      None,
      None,
      fields.into_iter().map(|(key, value)| (key.to_string(), value)),
    );
    let _ = self.harness.store.append_control_fact(&guard, &self.session, event).await;
  }

  async fn send(&mut self) {
    let id = self.fresh_id("m");
    let event = json!({"id": id, "type": "user", "actor": "user", "content": "made up",
      "request_id": format!("r-{id}")});
    self.inputs.push(event.clone());
    self.append(event).await;
  }

  async fn register(&mut self, inputs: Vec<String>) -> String {
    let run = self.fresh_id("run");
    let mut record = new_run(&self.session, &run);
    record.input_event_ids = inputs;
    let guard = self.harness.store.control_lock().await;
    let _ = self.harness.store.register_run_locked(&guard, &self.session, record, None).await;
    self.runs.push(run.clone());
    run
  }

  fn some_run(&mut self) -> Option<String> {
    self.rng.pick(&self.runs).cloned()
  }

  fn some_input(&mut self) -> Option<Value> {
    self.rng.pick(&self.inputs).cloned()
  }

  fn run_inputs(&self, run: &str) -> Vec<String> {
    self
      .harness
      .store
      .list_run_records_sync(&self.session)
      .expect("run records read")
      .into_iter()
      .find(|record| record.id == run)
      .map(|record| record.input_event_ids)
      .unwrap_or_default()
  }

  async fn finish(&mut self, run: &str, kind: RunOutcomeKind) {
    let mut outcome = RunOutcome::new(kind);
    outcome.input_event_ids = self.run_inputs(run);
    let _ = self.harness.dispatcher.finish_run(&self.session, run, outcome).await;
  }

  /// Chat content a real log holds: every type the fact scan keeps as a stand-in, and a `user`
  /// line whose content is not a string. Each carries a `request_id`, which the full event would
  /// turn into a message row were the rule not shared with the scan.
  async fn chat(&mut self) {
    const KINDS: [&str; 9] = [
      event_types::ASSISTANT,
      event_types::SYSTEM,
      event_types::RESULT,
      event_types::TOOL_USE,
      event_types::TOOL_RESULT,
      event_types::THINKING,
      event_types::RATE_LIMIT_EVENT,
      event_types::MASTER_DONE,
      event_types::USER,
    ];
    for _ in 0..1 + self.rng.below(3) {
      let kind = KINDS[self.rng.below(KINDS.len())];
      let id = self.fresh_id("chat");
      let request_id = format!("req_{id}");
      let content = if kind == event_types::USER {
        json!([{"type": "text", "text": "made up"}])
      } else {
        json!("made up")
      };
      self
        .append(json!({"id": id, "type": kind, "content": content, "request_id": request_id}))
        .await;
    }
  }

  /// One random step. `drain` runs the live writer, for the steps that need it between two writes.
  async fn step(&mut self, drain: &impl Fn(&Harness)) {
    let choice = self.rng.below(26);
    match choice {
      0..=3 => self.send().await,
      4 => {
        // A repeated line: the same id, which the fold ignores.
        if let Some(event) = self.some_input() {
          self.append(event).await;
        }
      }
      5 | 6 => {
        let run = self.register(Vec::new()).await;
        let guard = self.harness.store.control_lock().await;
        let _ = self.harness.dispatcher.claim_input_batch_locked(&guard, &self.session, &run, None);
      }
      7 => {
        if let Some(run) = self.some_run() {
          let _ = self.harness.store.record_launch(&self.session, &run, 999_999, "synthetic").await;
        }
      }
      8 => {
        if let Some(run) = self.some_run() {
          self.finish(&run, RunOutcomeKind::Success).await;
        }
      }
      9 => {
        if let Some(run) = self.some_run() {
          self.finish(&run, RunOutcomeKind::Failed).await;
        }
      }
      10 => {
        // A retry binds the same inputs.
        if let Some(run) = self.some_run() {
          let inputs = self.run_inputs(&run);
          self.register(inputs).await;
        }
      }
      11 => {
        if let Some(run) = self.some_run() {
          let request = self.fresh_id("stop");
          self.harness.stop_run(&self.session, &run, &request).await;
        }
      }
      12 => {
        if let Some(run) = self.some_run() {
          let stop = format!("launch-withheld:{run}");
          self.harness.stop_run(&self.session, &run, &stop).await;
          self
            .control(
              "run_launch_withheld",
              vec![("run_id", json!(run)), ("reason", json!("low disk"))],
            )
            .await;
        }
      }
      13 => {
        if let Some(input) = self.some_input() {
          self.control("task_input_acknowledged", vec![("input_ids", json!([input["id"]]))]).await;
        }
      }
      14 => {
        if let (Some(input), Some(run)) = (self.some_input(), self.some_run()) {
          self
            .append(
              json!({"type": "input_delivered", "input_event_id": input["id"], "run_id": run}),
            )
            .await;
        }
      }
      15 => {
        let request = self.fresh_id("close");
        self.harness.close_task(&self.session, &request, None).await;
      }
      16 => {
        let kind = if self.rng.below(4) == 0 { "clone_start" } else { "task_reopened" };
        self.control(kind, Vec::new()).await;
      }
      17 => {
        let pending: Vec<Value> = (0..self.rng.below(3))
          .filter_map(|_| self.some_input())
          .map(|input| json!({"input_id": input["id"]}))
          .collect();
        self.control("task_imported", vec![("pending_inputs", json!(pending))]).await;
      }
      18 => {
        // A message moved to another chat place and returned: the input is pending again.
        if let Some(input) = self.some_input() {
          self.control("listener_moved", vec![("input_ids", json!([input["id"]]))]).await;
          drain(&self.harness);
          let mut copy = input;
          copy[event_types::RETURNED_INPUT] = json!(true);
          self.returned = true;
          self.append(copy).await;
        }
      }
      19..=24 => self.chat().await,
      _ => {
        // A rolled back append followed by another one.
        let path = self.harness.store.chat_events_path(&self.session);
        let before = fs::metadata(&path).map_or(0, |meta| meta.len());
        // The lost line is longer than the next one, so the log's size and clock tick cannot both match.
        let lost = self.fresh_id("lost");
        self
          .append(json!({"id": lost, "type": "user", "actor": "user",
            "content": "a made-up line that the disk loses"}))
          .await;
        // While the database decides, that append answers at its commit. Chat content waits for the fsync, which covers
        // the line too, so the loss below is of a settled line and not a power cut of an owed one.
        self.append(json!({"type": "assistant", "content": "made up"})).await;
        drain(&self.harness);
        // Evict while the file still matches the cache: an eviction seals the folded facts under the
        // file's identity at that moment.
        self.harness.store.evict_recovery_history(&self.session);
        fs::OpenOptions::new()
          .write(true)
          .open(&path)
          .and_then(|file| file.set_len(before))
          .expect("the log truncates");
        self.send().await;
      }
    }
  }

  fn assert_rows_follow(&self, writer: &Store, seed: u64, step: usize) {
    let (stored, derived, waiting) =
      writer.message_rows_for_test(&self.session).expect("the rows read");
    let only = |from: &[String], other: &[String]| -> Vec<String> {
      from
        .iter()
        .filter(|row| !other.contains(row))
        .map(|row| row[..row.find(", data:").unwrap_or(row.len())].replace(&self.session, "S"))
        .collect()
    };
    assert_eq!(
      (only(&stored, &derived), only(&derived, &stored)),
      (Vec::new(), Vec::new()),
      "seed {seed} step {step}: (only stored, only derived)"
    );
    let mut waiting = waiting;
    let mut pending: Vec<String> = self
      .harness
      .dispatcher
      .all_pending_inputs(&self.session)
      .map(|events| {
        events
          .iter()
          .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
          .collect()
      })
      .unwrap_or_default();
    if self.returned {
      waiting.sort();
      pending.sort();
    }
    assert_eq!(waiting, pending, "seed {seed} step {step}");
  }
}

/// Run `steps` random steps of one history. With `drop_fold`, a second store with no fold writes each drain.
async fn run_history(seed: u64, steps: usize, drop_fold: bool) {
  let mut history = History::new(seed).await;
  let session = history.session.clone();
  let drain = move |harness: &Harness| {
    // The writer's event cache is warm, as a serving store's is: its passes fold the full events
    // while the file derivation still sees the scan's stand-ins.
    if drop_fold {
      let writer = fresh_store(harness);
      if !writer.holds_cached_history(&session) {
        let _ = writer.load_chat_events_sync(&session);
      }
      harness.store.drain_state_notes_through(&writer);
    } else {
      if !harness.store.holds_cached_history(&session) {
        let _ = harness.store.load_chat_events_sync(&session);
      }
      harness.store.drain_state_notes_through(&harness.store);
    }
  };
  drain(&history.harness);
  for step in 0..steps {
    history.step(&drain).await;
    drain(&history.harness);
    if drop_fold {
      history.assert_rows_follow(&fresh_store(&history.harness), seed, step);
    } else {
      history.assert_rows_follow(&history.harness.store, seed, step);
    }
  }
}

#[tokio::test]
async fn live_rows_follow_a_random_history() {
  run_history(0x5eed_1234, 25, false).await;
}

#[tokio::test]
async fn live_rows_follow_a_random_history_from_a_checkpoint() {
  run_history(0x5eed_1234, 15, true).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn live_rows_follow_many_random_histories() {
  for seed in 1..=40_u64 {
    let seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    run_history(seed, 150, false).await;
    run_history(seed, 60, true).await;
  }
}

/// A random history with the database deciding and every sync of the log held until the step waits for it. At random
/// waits, the owed rows are exactly the fact lines that a power cut would take; after each step, everything is
/// settled and the rows equal the files.
async fn run_owed_history(seed: u64, steps: usize) {
  skip_merge_wait();
  let mut history = History::new(seed).await;
  let session = history.session.clone();
  let store = Arc::clone(&history.harness.store);
  let drain = {
    let session = session.clone();
    move |harness: &Harness| {
      if !harness.store.holds_cached_history(&session) {
        let _ = harness.store.load_chat_events_sync(&session);
      }
      harness.store.drain_state_notes_through(&harness.store);
    }
  };
  store.sync_state(|| false).expect("the state import runs");
  drain(&history.harness);
  enable_database_authority(&store);
  let path = store.chat_events_path(&session);
  let mut checks = Rng(seed.rotate_left(17) | 1);
  let mut cut_lines = 0;
  for step in 0..steps {
    let mut hold = hold_append_syncs(&store, &path);
    let drain_in_step = drain.clone();
    let running = tokio::spawn(async move {
      history.step(&drain_in_step).await;
      history
    });
    while !running.is_finished() {
      tokio::time::sleep(Duration::from_millis(1)).await;
      if !hold.reached() {
        continue;
      }
      if checks.below(2) == 0 {
        let (owed, cut) = store.owed_against_cut_for_test(&session);
        assert_eq!(owed, cut, "seed {seed} step {step}");
        cut_lines += cut.len();
      }
      // The new gate stands before the old one opens.
      let next = hold_append_syncs(&store, &path);
      drop(std::mem::replace(&mut hold, next));
    }
    history = running.await.expect("the step ends");
    drop(hold);
    wait_for_background_syncs();
    drain(&history.harness);
    // A last fact line, so the log's mark has to equal the file.
    history.send().await;
    // The send answers at its commit. Chat content waits for the log's fsync, which is what settles the send.
    history.append(json!({"type": "assistant", "content": "made up"})).await;
    wait_for_background_syncs();
    drain(&history.harness);
    assert_eq!(store.unsettled_for_test(&session), Vec::<String>::new(), "seed {seed} step {step}");
    history.assert_rows_follow(&store, seed, step);
    assert!(store.check_state().expect("the rows compare"), "seed {seed} step {step}");
  }
  assert!(cut_lines > 0, "seed {seed}: no check met an unsynced fact line");
}

#[tokio::test(flavor = "multi_thread")]
async fn owed_rows_follow_a_random_history_under_held_syncs() {
  run_owed_history(0x5eed_1234, 5).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn owed_rows_follow_many_random_histories() {
  for seed in 1..=20_u64 {
    run_owed_history(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 100).await;
  }
}

/// Line, record and metadata writes of one session from several threads, drained after every burst:
/// the rows equal the files. With `drop_fold`, a second store with no fold writes the drains.
async fn run_threaded_history(seed: u64, rounds: usize, drop_fold: bool) {
  let history = History::new(seed).await;
  let session = history.session.clone();
  let store = Arc::clone(&history.harness.store);
  store.sync_state(|| false).expect("the state import runs");
  for round in 0..rounds {
    let mut rng = Rng(seed ^ (round as u64 + 1));
    let lines: Vec<_> = (0..2)
      .map(|writer| {
        let (store, session) = (Arc::clone(&store), session.clone());
        let pause = rng.below(3);
        tokio::spawn(async move {
          for step in 0..4 {
            let id = format!("m-{round}-{writer}-{step}");
            let send = json!({"id": id, "type": "user", "actor": "user", "content": "made up"});
            let _ = store.append_chat_event(&session, send).await;
            if step == pause {
              tokio::task::yield_now().await;
              let delivered =
                json!({"type": "input_delivered", "input_event_id": id, "run_id": "run-x"});
              let _ = store.append_chat_event(&session, delivered).await;
            }
          }
        })
      })
      .collect();
    let records = {
      let (store, dispatcher) = (Arc::clone(&store), Arc::clone(&history.harness.dispatcher));
      let session = session.clone();
      let bound = format!("m-{round}-0-{}", rng.below(4));
      let succeeds = rng.below(2) == 0;
      tokio::spawn(async move {
        let run = format!("run-{round}");
        let mut record = new_run(&session, &run);
        record.input_event_ids = vec![bound.clone()];
        {
          let guard = store.control_lock().await;
          let _ = store.register_run_locked(&guard, &session, record, None).await;
        }
        let _ = store.record_launch(&session, &run, 999_999, "synthetic").await;
        let kind = if succeeds { RunOutcomeKind::Success } else { RunOutcomeKind::Failed };
        let mut outcome = RunOutcome::new(kind);
        outcome.input_event_ids = vec![bound];
        let _ = dispatcher.finish_run(&session, &run, outcome).await;
      })
    };
    let metadata = {
      let (store, session) = (Arc::clone(&store), session.clone());
      tokio::spawn(async move {
        for step in 0..4 {
          let _ = store.rename_session(&session, &format!("name-{round}-{step}")).await;
        }
      })
    };
    for task in lines.into_iter().chain([records, metadata]) {
      task.await.expect("a writer finishes");
    }
    let writer = if drop_fold { Some(fresh_store(&history.harness)) } else { None };
    let writer = writer.as_ref().unwrap_or(&store);
    if !writer.holds_cached_history(&session) {
      let _ = writer.load_chat_events_sync(&session);
    }
    store.drain_state_notes_through(writer);
    history.assert_rows_follow(writer, seed, round);
    assert!(writer.check_state().expect("the rows compare"), "seed {seed} round {round}");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn live_rows_follow_writes_from_several_threads() {
  for seed in 1..=10_u64 {
    let seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    run_threaded_history(seed, 12, false).await;
    run_threaded_history(seed, 6, true).await;
  }
}

/// The chat-content lines a real log holds: every type the fact scan keeps as a stand-in, each
/// with a `request_id`, and a `user` line whose content is a list. The live writer folds the full
/// events on a warm cache and the file derivation sees their stand-ins; neither gives them a row.
#[tokio::test]
async fn chat_content_lines_get_no_message_row() {
  let seed = 0x5eed_4321;
  let mut history = History::new(seed).await;
  let drain = |harness: &Harness| harness.store.drain_state_notes_through(&harness.store);
  drain(&history.harness);
  for kind in [
    event_types::ASSISTANT,
    event_types::SYSTEM,
    event_types::RESULT,
    event_types::TOOL_USE,
    event_types::TOOL_RESULT,
    event_types::THINKING,
    event_types::RATE_LIMIT_EVENT,
    event_types::MASTER_DONE,
  ] {
    let id = history.fresh_id("chat");
    let request_id = format!("req_{id}");
    history
      .append(json!({"id": id, "type": kind, "content": "made up", "request_id": request_id}))
      .await;
  }
  let id = history.fresh_id("chat");
  let request_id = format!("req_{id}");
  history
    .append(json!({
      "id": id,
      "type": "user",
      "content": [{"type": "text", "text": "made up"}],
      "request_id": request_id,
    }))
    .await;
  history.send().await;
  // A serving store's event cache is warm: the live passes fold the full events while the file
  // derivation sees the scan's stand-ins.
  history.harness.store.load_chat_events_sync(&history.session).unwrap();
  drain(&history.harness);
  let (stored, _, _) = history.harness.store.message_rows_for_test(&history.session).unwrap();
  assert!(stored.iter().all(|row| !row.contains("chat-")), "{stored:?}");
  history.assert_rows_follow(&history.harness.store, seed, 0);
}
