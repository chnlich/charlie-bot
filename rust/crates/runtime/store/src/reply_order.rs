//! The order rule for answered user messages: which inputs a turn received, and whether a reply follows each receipt.
//!
//! A turn's received inputs are the input ids on its run record. An input's receipt time is the time of its
//! `input_delivered` row under that run, or else the run's start time when the turn received it as a start input, or
//! else the run's claim time when the run never launched. A reply answers a received input when the reply's log time is
//! later than its receipt time. The rule reads only records the server already wrote, so a turn that a restart resumed
//! is judged like a turn no restart interrupted.
//!
//! Every reader that asks whether a user message was answered, or whether a message was ever received, calls this
//! module. The web reply package, the chat-thread core, and the Discord and Feishu reads are the callers.

use std::borrow::Borrow;
use std::cell::OnceCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use charliebot_core::event_types::{
  EventFields, INPUT_DELIVERED, INPUT_EVENT_ID, MASTER_DONE, RUN_FINISHED, RUN_ID,
};
use charliebot_core::logging::STORE_LOG_TARGET;

use crate::event_origin;
use crate::event_types::ChatEvent;
use crate::input_receipts::master_done_input_event_ids;
use crate::metadata::UtcDateTime;
use crate::run_records::{RunKind, RunRecord};
use crate::{CompactValue, SharedChatEvent, Store, StoreError, StoreResult};

/// One input a turn received, with the moment it was received.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
  /// The id of the chat event the turn received.
  pub input_event_id: String,
  /// The run that received the input.
  pub run_id: String,
  /// The moment the run received the input.
  pub at: UtcDateTime,
}

/// The running manager turn's receipts and only the input events they name.
pub struct RunningReceiptHistory {
  pub run: Option<RunRecord>,
  pub receipts: Vec<Receipt>,
  pub input_events: HashMap<String, ChatEvent>,
}

/// The inputs `run` received, in the order its record claims them. Each of its `input_event_ids` is timed by its
/// `input_delivered` row under this run, or else by the undelivered receipt time.
///
/// The `input_delivered` row of another run never times this run's input.
pub fn receipts<E: Borrow<ChatEvent>>(run: &RunRecord, events: &[E]) -> StoreResult<Vec<Receipt>> {
  ReceiptLog::new(events).receipts(run)
}

/// One log indexed for receipt times. A reader of many runs builds it once, so each input costs one lookup instead of a
/// scan of the log.
struct ReceiptLog<'a> {
  /// The first `input_delivered` row of each (run id, input id).
  deliveries: HashMap<(&'a str, &'a str), &'a ChatEvent>,
  /// The first event of each id, built when a run first needs an input's own time.
  by_id: OnceCell<HashMap<&'a str, &'a ChatEvent>>,
  events: Vec<&'a ChatEvent>,
}

impl<'a> ReceiptLog<'a> {
  fn new<E: Borrow<ChatEvent>>(events: &'a [E]) -> Self {
    let events: Vec<&ChatEvent> = events.iter().map(Borrow::borrow).collect();
    let mut deliveries = HashMap::new();
    for &event in &events {
      if event_type(event) != Some(INPUT_DELIVERED) {
        continue;
      }
      if let (Some(run_id), Some(input_event_id)) = (
        event.get(RUN_ID).and_then(CompactValue::as_str),
        event.get(INPUT_EVENT_ID).and_then(CompactValue::as_str),
      ) {
        deliveries.entry((run_id, input_event_id)).or_insert(event);
      }
    }
    Self { deliveries, by_id: OnceCell::new(), events }
  }

  fn receipts(&self, run: &RunRecord) -> StoreResult<Vec<Receipt>> {
    let mut receipts = Vec::with_capacity(run.input_event_ids.len());
    for input_event_id in &run.input_event_ids {
      let at = match self.deliveries.get(&(run.id.as_str(), input_event_id.as_str())) {
        Some(event) => event_time(event, INPUT_DELIVERED)?,
        None => self.undelivered_receipt_time(run, input_event_id)?,
      };
      receipts.push(Receipt { input_event_id: input_event_id.clone(), run_id: run.id.clone(), at });
    }
    Ok(receipts)
  }

  /// The receipt time of `run`'s input that no `input_delivered` row under this run times: the run's start time, else
  /// its claim time. A run recorded before claims carried a time has neither, so the input's own log time stands in for
  /// it, and the recovery is logged. An input whose event the loaded log lacks has no time to stand in.
  fn undelivered_receipt_time(
    &self,
    run: &RunRecord,
    input_event_id: &str,
  ) -> StoreResult<UtcDateTime> {
    if let Some(started_at) = run.started_at {
      return Ok(started_at);
    }
    if let Some(claimed_at) = run.claimed_at {
      return Ok(claimed_at);
    }
    let by_id = self.by_id.get_or_init(|| {
      let mut by_id = HashMap::new();
      for &event in &self.events {
        if let Some(id) = event.get("id").and_then(CompactValue::as_str) {
          by_id.entry(id).or_insert(event);
        }
      }
      by_id
    });
    let input = by_id.get(input_event_id).ok_or_else(|| {
      StoreError::new(format!(
        "run {} received input {input_event_id}, which has no receipt time and whose event the loaded log lacks",
        run.id
      ))
    })?;
    tracing::info!(
      target: STORE_LOG_TARGET,
      run_id = %run.id,
      input_event_id,
      "run_input_time_recovered: the run records no receipt time, so the input's log time stands in"
    );
    event_time(input, "input")
  }
}

/// Whether the log holds a `reply_type` event later than `receipt`: the order rule itself. A reply at the receipt's
/// own instant does not follow it.
pub fn answered<E: Borrow<ChatEvent>>(
  receipt: &Receipt,
  events: &[E],
  reply_type: &str,
) -> StoreResult<bool> {
  for event in events {
    let event: &ChatEvent = event.borrow();
    if event_type(event) != Some(reply_type) {
      continue;
    }
    if event_time(event, reply_type)? > receipt.at {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The receipts of the turn that `done` ends. `done` names its run, and a `master_done` without a run id is an error.
pub fn turn_receipts<D: EventFields, E: Borrow<ChatEvent>>(
  store: &Store,
  session_id: &str,
  done: &D,
  events: &[E],
) -> StoreResult<Vec<Receipt>> {
  let run_id = done
    .field(RUN_ID)
    .and_then(EventFields::as_str_field)
    .filter(|run_id| !run_id.is_empty())
    .ok_or_else(|| {
      StoreError::new("the master_done event carries no run_id; its turn's receipts are unknown")
    })?;
  let run = store
    .read_run_sync(session_id, run_id)?
    .ok_or_else(|| StoreError::not_found(format!("run {run_id} not found in task {session_id}")))?;
  receipts(&run, events)
}

/// The receipts of the session's running manager turn: the newest manager run whose record has no end time, in the run
/// records' canonical order. A session with no such run has no running turn, and its receipts are empty.
pub fn running_receipts<E: Borrow<ChatEvent>>(
  store: &Store,
  session_id: &str,
  events: &[E],
) -> StoreResult<Vec<Receipt>> {
  let running = running_manager_run(store, session_id)?;
  match running {
    Some(run) => receipts(&run, events),
    None => Ok(Vec::new()),
  }
}

/// The running manager turn's receipts for a reader that holds only the log's end, `held`, with the inputs of the turn
/// that stand before it: a message written while the previous turn ran waits before that turn's `master_done`. Those
/// come back in history order, each looked up by id; an input the history lacks has no receipt here.
/// An input's `input_delivered` row under this run follows the run's start, so a `held` part that runs from the
/// previous `master_done` to the log's end times each input as the whole log does.
pub fn running_turn_receipts(
  store: &Store,
  session_id: &str,
  held: &[SharedChatEvent],
) -> StoreResult<(Vec<ChatEvent>, Vec<Receipt>)> {
  let Some(mut run) = running_manager_run(store, session_id)? else {
    return Ok(Default::default());
  };
  let mut known: HashSet<String> = held
    .iter()
    .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
    .collect();
  let missing: Vec<_> =
    run.input_event_ids.iter().filter(|id| !known.contains(*id)).cloned().collect();
  let mut earlier = Vec::new();
  // The history index orders the ids but may keep only an event's id and type.
  for indexed in store.chat_events_by_ids_in_history_order_sync(session_id, &missing)? {
    if let Some(id) = indexed.get("id").and_then(CompactValue::as_str)
      && let Some(event) = store.stored_event_sync(session_id, id)?
    {
      known.insert(id.to_string());
      earlier.push(event);
    }
  }
  run.input_event_ids.retain(|id| known.contains(id));
  let events: Vec<&ChatEvent> = earlier.iter().chain(held.iter().map(Borrow::borrow)).collect();
  let receipts = receipts(&run, &events)?;
  Ok((earlier, receipts))
}

/// The newest manager turn whose run record has no end time.
pub fn running_manager_run(store: &Store, session_id: &str) -> StoreResult<Option<RunRecord>> {
  Ok(
    store
      .list_run_records_sync(session_id)?
      .into_iter()
      .rfind(|run| run.kind == RunKind::ManagerTurn && run.ended_at.is_none()),
  )
}

/// The newest running manager turn's receipt range, with only its named input events and delivery facts.
pub fn running_receipt_history(
  store: &Store,
  session_id: &str,
) -> StoreResult<RunningReceiptHistory> {
  let run = running_manager_run(store, session_id)?;
  let Some(run) = run else {
    return Ok(RunningReceiptHistory {
      run: None,
      receipts: Vec::new(),
      input_events: HashMap::new(),
    });
  };
  let deliveries =
    store.input_deliveries_for_run_sync(session_id, &run.id, &run.input_event_ids)?;
  let input_events = store.stored_events_sync(session_id, &run.input_event_ids)?;
  let mut receipts = Vec::with_capacity(run.input_event_ids.len());
  for input_event_id in &run.input_event_ids {
    let at = match deliveries.get(input_event_id) {
      Some(event) => event_time(event, INPUT_DELIVERED)?,
      None => match (run.started_at, run.claimed_at) {
        (Some(at), _) | (None, Some(at)) => at,
        (None, None) => {
          let input = input_events.get(input_event_id).ok_or_else(|| {
            StoreError::new(format!(
              "run {} received input {input_event_id}, which has no receipt time and whose event the loaded log lacks",
              run.id
            ))
          })?;
          tracing::info!(
            target: STORE_LOG_TARGET,
            run_id = %run.id,
            input_event_id,
            "run_input_time_recovered: the run records no receipt time, so the input's log time stands in"
          );
          event_time(input, "input")?
        }
      },
    };
    receipts.push(Receipt { input_event_id: input_event_id.clone(), run_id: run.id.clone(), at });
  }
  Ok(RunningReceiptHistory { run: Some(run), receipts, input_events })
}

/// The input ids that the session's finished manager turns received. Each `master_done` contributes its input ids,
/// united with the receipts of the run it names. Each `run_finished` of a finished manager turn contributes its input
/// ids, united with the input ids on the run record. If either event lacks a run id or the writing session lacks the run
/// record, only the event's recorded input ids count. A `run_finished` with a known non-manager run contributes
/// nothing. For copied events, `event_origin` finds the writing session. `events` is the session's log or a suffix of it.
pub fn received_by_finished_turns<E: Borrow<ChatEvent>>(
  store: &Store,
  session_id: &str,
  events: &[E],
) -> StoreResult<HashSet<String>> {
  let own_runs: HashMap<String, RunRecord> =
    store.list_run_records_sync(session_id)?.into_iter().map(|run| (run.id.clone(), run)).collect();
  let mut copied_runs = HashMap::new();
  let mut missing = HashSet::new();
  let mut received = HashSet::new();
  let log = ReceiptLog::new(events);
  for (event, writer) in events.iter().zip(event_origin::writers(session_id, events)?) {
    let event: &ChatEvent = event.borrow();
    let kind = event_type(event);
    if !matches!(kind, Some(MASTER_DONE | RUN_FINISHED)) {
      continue;
    }
    let Some(run_id) =
      event.get(RUN_ID).and_then(CompactValue::as_str).filter(|run_id| !run_id.is_empty())
    else {
      received.extend(master_done_input_event_ids(event));
      continue;
    };
    let run = if writer == session_id {
      own_runs.get(run_id)
    } else {
      let record = match copied_runs.entry((writer, run_id)) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(event_origin::copied_run(store, writer, run_id)?),
      };
      record.as_ref()
    };
    let Some(run) = run else {
      missing.insert((writer, run_id));
      received.extend(master_done_input_event_ids(event));
      continue;
    };
    if kind == Some(MASTER_DONE) {
      received.extend(master_done_input_event_ids(event));
      received.extend(log.receipts(run)?.into_iter().map(|receipt| receipt.input_event_id));
    } else if run.kind == RunKind::ManagerTurn {
      received.extend(master_done_input_event_ids(event));
      received.extend(run.input_event_ids.iter().cloned());
    }
  }
  if !missing.is_empty() {
    tracing::warn!(
      target: STORE_LOG_TARGET,
      session_id,
      missing_runs = missing.len(),
      "using finished events' input ids for runs without records"
    );
  }
  Ok(received)
}

fn event_type(event: &ChatEvent) -> Option<&str> {
  event.get("type").and_then(CompactValue::as_str)
}

/// The event's log time, parsed. A missing or unparsable time is an error naming the event kind.
fn event_time(event: &ChatEvent, kind: &str) -> StoreResult<UtcDateTime> {
  let timestamp = event
    .get("timestamp")
    .and_then(CompactValue::as_str)
    .ok_or_else(|| StoreError::new(format!("a {kind} event carries no timestamp")))?;
  UtcDateTime::parse(timestamp)
    .map_err(|error| StoreError::new(format!("a {kind} event has a bad timestamp: {error}")))
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::*;

  fn event(value: Value) -> ChatEvent {
    ChatEvent::from_value(&value)
  }

  fn run(input_event_ids: &[&str], started_at: &str) -> RunRecord {
    serde_json::from_value(json!({
      "id": "run-1",
      "session_id": "session",
      "kind": "manager_turn",
      "input_event_ids": input_event_ids,
      "started_at": started_at,
    }))
    .expect("the run record decodes")
  }

  fn delivered(input_event_id: &str, run_id: &str, timestamp: &str) -> ChatEvent {
    event(json!({
      "type": INPUT_DELIVERED,
      "id": format!("delivered-{input_event_id}"),
      "input_event_id": input_event_id,
      "run_id": run_id,
      "timestamp": timestamp,
    }))
  }

  fn write_run(store: &Store, session_id: &str, run: Value) {
    let run_id = run["id"].as_str().expect("a test run carries its id");
    let path = store.run_metadata_path(session_id, run_id);
    std::fs::create_dir_all(path.parent().expect("run directory")).expect("run directory");
    std::fs::write(&path, run.to_string()).expect("run record");
  }

  #[test]
  fn a_start_input_is_received_at_the_run_start_and_a_delivered_input_at_its_delivery() {
    let run = run(&["start-input", "delivered-input"], "2026-11-02T08:20:30.250000Z");
    let events = [
      delivered("delivered-input", "run-1", "2026-11-02T08:22:15.500000+00:00"),
      delivered("start-input", "other-run", "2026-11-02T08:30:00Z"),
    ];

    let receipts = receipts(&run, &events).expect("the receipts read");

    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0].input_event_id, "start-input");
    assert_eq!(receipts[0].at, UtcDateTime::parse("2026-11-02T08:20:30.250000Z").unwrap());
    assert_eq!(receipts[1].input_event_id, "delivered-input");
    assert_eq!(receipts[1].at, UtcDateTime::parse("2026-11-02T08:22:15.500000Z").unwrap());
    assert_eq!(receipts[1].run_id, "run-1");
  }

  #[test]
  fn an_input_of_a_run_that_never_launched_is_timed_by_its_claim() {
    let run: RunRecord = serde_json::from_value(json!({
      "id": "run-1",
      "session_id": "session",
      "kind": "manager_turn",
      "input_event_ids": ["queued-input"],
      "claimed_at": "2026-11-02T08:21:00Z",
    }))
    .expect("the run record decodes");
    let events: [ChatEvent; 0] = [];

    let receipts = receipts(&run, &events).expect("the receipts read");

    assert_eq!(receipts[0].at, UtcDateTime::parse("2026-11-02T08:21:00Z").unwrap());
  }

  #[test]
  fn a_queued_run_recorded_without_a_time_is_timed_by_its_input_event_in_the_running_turn() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let session_id = "session";
    write_run(
      &store,
      session_id,
      json!({
        "id": "legacy-run",
        "session_id": session_id,
        "kind": "manager_turn",
        "input_event_ids": ["legacy-input"],
      }),
    );
    let events =
      [event(json!({"type": "user", "id": "legacy-input", "timestamp": "2026-11-02T08:20:00Z"}))];

    let receipts =
      running_receipts(&store, session_id, &events).expect("the running turn's receipts read");

    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].input_event_id, "legacy-input");
    assert_eq!(receipts[0].at, UtcDateTime::parse("2026-11-02T08:20:00Z").unwrap());
  }

  /// A claim writes the input ids and their claim time in one record write, and registering a run with input ids
  /// stamps the same time, so a run that never launches keeps a time for its input.
  #[tokio::test]
  async fn an_input_bound_to_a_run_is_stamped_with_the_same_record_write() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let run = |id: &str, inputs: Value| {
      serde_json::from_value::<RunRecord>(json!({
        "id": id,
        "session_id": "synthetic",
        "kind": "manager_turn",
        "input_event_ids": inputs,
      }))
      .unwrap()
    };
    let guard = store.control_lock().await;
    store
      .register_run_locked(&guard, "synthetic", run("run-claimed", json!([])), None)
      .await
      .unwrap();
    assert!(store.read_run_sync("synthetic", "run-claimed").unwrap().unwrap().claimed_at.is_none());

    store
      .claim_input_events_locked(&guard, "synthetic", "run-claimed", &["input-a".to_string()])
      .unwrap();

    let claimed = store.read_run_sync("synthetic", "run-claimed").unwrap().unwrap();
    assert_eq!(claimed.input_event_ids, ["input-a"]);
    assert!(claimed.claimed_at.is_some(), "the claim writes its time with the input ids");

    store
      .register_run_locked(&guard, "synthetic", run("run-retry", json!(["input-b"])), None)
      .await
      .unwrap();
    let registered = store.read_run_sync("synthetic", "run-retry").unwrap().unwrap();
    assert!(
      registered.claimed_at.is_some(),
      "a run registered with inputs is stamped as it is written"
    );
  }

  #[test]
  fn a_reply_before_the_receipt_does_not_answer_it_and_one_after_does() {
    let receipt = Receipt {
      input_event_id: "input-1".to_string(),
      run_id: "run-1".to_string(),
      at: UtcDateTime::parse("2026-11-02T08:22:00Z").unwrap(),
    };
    let before = [event(json!({"type": "web_reply", "timestamp": "2026-11-02T08:21:59Z"}))];
    let after = [event(json!({"type": "web_reply", "timestamp": "2026-11-02T08:22:01Z"}))];

    assert!(!answered(&receipt, &before, "web_reply").expect("the order rule reads"));
    assert!(answered(&receipt, &after, "web_reply").expect("the order rule reads"));
  }

  #[test]
  fn another_reply_type_does_not_answer_a_web_receipt() {
    let receipt = Receipt {
      input_event_id: "input-1".to_string(),
      run_id: "run-1".to_string(),
      at: UtcDateTime::parse("2026-11-02T08:22:00Z").unwrap(),
    };
    let events = [event(json!({"type": "slack_reply", "timestamp": "2026-11-02T08:23:00Z"}))];

    assert!(!answered(&receipt, &events, "web_reply").expect("the order rule reads"));
  }

  #[test]
  fn a_finished_turn_received_the_inputs_of_its_master_done_and_of_its_run() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let session_id = "session";
    write_run(
      &store,
      session_id,
      json!({
        "id": "resumed-run",
        "session_id": session_id,
        "kind": "manager_turn",
        "input_event_ids": ["resumed-input"],
        "started_at": "2026-11-02T08:20:30.250000Z",
      }),
    );
    // A resumed turn loses its master_done input ids. The run record still names what it received.
    let events =
      [event(json!({"type": MASTER_DONE, "run_id": "resumed-run", "input_event_ids": []}))];

    let received =
      received_by_finished_turns(&store, session_id, &events).expect("the received ids read");
    assert_eq!(received, HashSet::from(["resumed-input".to_string()]));

    let invalid = [events[0].clone(), delivered("resumed-input", "resumed-run", "invalid")];
    assert!(received_by_finished_turns(&store, session_id, &invalid).is_err());

    // A master_done written before the run id existed contributes its recorded input ids alone.
    let legacy = [event(json!({"type": MASTER_DONE, "input_event_ids": ["legacy-input"]}))];
    let received =
      received_by_finished_turns(&store, session_id, &legacy).expect("the legacy ids read");
    assert_eq!(received, HashSet::from(["legacy-input".to_string()]));
  }

  #[test]
  fn a_failed_manager_turns_run_finished_receives_inputs_without_a_start_time() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let session_id = "session";
    write_run(
      &store,
      session_id,
      json!({
        "id": "quota-run",
        "session_id": session_id,
        "kind": "manager_turn",
        "input_event_ids": ["run-input"],
        "ended_at": "2026-11-02T08:20:30.250000Z",
      }),
    );
    let events = [event(json!({
      "type": RUN_FINISHED,
      "run_id": "quota-run",
      "outcome": "failed",
      "input_event_ids": ["event-input"],
    }))];

    let received =
      received_by_finished_turns(&store, session_id, &events).expect("the received ids read");

    assert_eq!(received, HashSet::from(["event-input".to_string(), "run-input".to_string()]));
  }

  #[test]
  fn a_run_finished_of_a_non_manager_run_contributes_nothing() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let session_id = "session";
    write_run(
      &store,
      session_id,
      json!({
        "id": "worker-run",
        "session_id": session_id,
        "kind": "work",
        "input_event_ids": ["worker-input"],
        "started_at": "2026-11-02T08:20:30.250000Z",
        "ended_at": "2026-11-02T08:30:30.250000Z",
      }),
    );
    let events = [event(json!({
      "type": RUN_FINISHED,
      "run_id": "worker-run",
      "outcome": "failed",
      "input_event_ids": ["worker-event-input"],
    }))];

    let received =
      received_by_finished_turns(&store, session_id, &events).expect("the received ids read");

    assert!(received.is_empty());
  }

  #[test]
  fn a_run_finished_without_a_run_id_contributes_its_recorded_input_ids() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let events = [event(
      json!({"type": RUN_FINISHED, "outcome": "failed", "input_event_ids": ["recorded-input"]}),
    )];

    let received =
      received_by_finished_turns(&store, "session", &events).expect("the received ids read");

    assert_eq!(received, HashSet::from(["recorded-input".to_string()]));
  }

  #[test]
  fn run_finished_with_a_missing_record_keeps_its_inputs() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let events = [event(json!({
      "type": RUN_FINISHED, "run_id": "lost", "input_event_ids": ["input"]
    }))];

    let received = received_by_finished_turns(&store, "session", &events).unwrap();
    assert_eq!(received, HashSet::from(["input".to_string()]));
  }

  #[test]
  fn master_done_with_a_missing_record_keeps_its_inputs() {
    let (_home, store) = crate::store::test_support::make_test_store();
    let events = [event(json!({
      "type": MASTER_DONE, "run_id": "lost", "input_event_ids": ["input"]
    }))];

    let received = received_by_finished_turns(&store, "session", &events).unwrap();
    assert_eq!(received, HashSet::from(["input".to_string()]));
  }

  #[test]
  fn a_malformed_record_is_not_a_missing_record() {
    let (_home, store) = crate::store::test_support::make_test_store();
    write_run(&store, "session", json!({"id": "bad"}));
    std::fs::write(store.run_metadata_path("session", "bad"), "{").unwrap();
    let events = [event(json!({"type": RUN_FINISHED, "run_id": "bad"}))];

    assert!(received_by_finished_turns(&store, "session", &events).is_err());
  }
}
