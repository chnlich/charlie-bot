//! Which session wrote each event of a chat log, and the run record that an event written elsewhere names.
//!
//! A clone or elone log opens with a copy of its source's event lines, then a `clone_start` marker naming that source
//! (`session_fork`). The run records stay with the source. So the writer of an event is the session named by the first
//! `clone_start` after it, and an event with no later marker was written by the session that owns the log.

use std::borrow::Borrow;

use charliebot_core::event_types::{CLONE_START, EventFields, MASTER_DONE, RUN_FINISHED, RUN_ID};

use crate::event_types::ChatEvent;
use crate::metadata::PARENT_SESSION_ID;
use crate::run_records::RunRecord;
use crate::{CompactValue, Store, StoreError, StoreResult};

/// The event types a reader of finished turns needs: the turn ends, and the fork marker that names their writer.
pub(crate) const FINISHED_TURN_TYPES: [&str; 3] = [MASTER_DONE, RUN_FINISHED, CLONE_START];

/// The writer of each of `events`, in order, where `events` is the log of `session_id` or a suffix of it.
pub(crate) fn writers<'a, E: Borrow<ChatEvent>>(
  session_id: &'a str,
  events: &'a [E],
) -> StoreResult<Vec<&'a str>> {
  let mut writer = session_id;
  let mut writers = Vec::with_capacity(events.len());
  for event in events.iter().rev() {
    let event: &ChatEvent = event.borrow();
    writers.push(writer);
    if event.get("type").and_then(CompactValue::as_str) == Some(CLONE_START) {
      writer = marker_source(event)?;
    }
  }
  writers.reverse();
  Ok(writers)
}

/// The session that the log names as the writer of the first event that `is_event` picks, or `None` when the log owns
/// that event or holds none. As with [`writers`], a fork cut inside copied history names a later session than the first
/// writer, whose own log names the one before it.
pub(crate) fn copied_from<'a>(
  mut events: impl Iterator<Item = &'a ChatEvent>,
  is_event: impl Fn(&ChatEvent) -> bool,
) -> StoreResult<Option<&'a str>> {
  if !events.any(is_event) {
    return Ok(None);
  }
  events
    .find(|event| event.get("type").and_then(CompactValue::as_str) == Some(CLONE_START))
    .map(marker_source)
    .transpose()
}

/// The record of run `run_id`, named by an event that `writers` gives to the session `writer`, another session than the
/// reader.
///
/// A fork cut inside `writer`'s own copied history leaves `writer`'s marker behind, so `writers` stops one session
/// short. `writer`'s log still holds the marker, so a `writer` without the record is asked who wrote the event there.
pub(crate) fn copied_run(
  store: &Store,
  writer: &str,
  run_id: &str,
) -> StoreResult<Option<RunRecord>> {
  let mut writer = writer.to_string();
  loop {
    if let Some(run) = store.read_run_sync(&writer, run_id)? {
      return Ok(Some(run));
    }
    writer = match earlier_writer(store, &writer, run_id)? {
      Some(source) => source,
      None => return Ok(None),
    };
  }
}

/// The source that the log of `session_id` copied the end of run `run_id` from, when it did copy it.
fn earlier_writer(store: &Store, session_id: &str, run_id: &str) -> StoreResult<Option<String>> {
  let history = store.load_typed_facts_view_sync(session_id, &FINISHED_TURN_TYPES)?;
  let mut events = history.iter();
  let ends_run = |event: &ChatEvent| {
    matches!(event.get("type").and_then(CompactValue::as_str), Some(MASTER_DONE | RUN_FINISHED))
      && event.field(RUN_ID).and_then(EventFields::as_str_field) == Some(run_id)
  };
  if !events.any(ends_run) {
    return Ok(None);
  }
  events
    .find(|event| event.get("type").and_then(CompactValue::as_str) == Some(CLONE_START))
    .map(|marker| marker_source(marker).map(str::to_string))
    .transpose()
}

/// The source session that a `clone_start` marker names.
pub(crate) fn marker_source(marker: &ChatEvent) -> StoreResult<&str> {
  marker
    .get(PARENT_SESSION_ID)
    .and_then(CompactValue::as_str)
    .ok_or_else(|| StoreError::new(format!("a {CLONE_START} event names no {PARENT_SESSION_ID}")))
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use serde_json::json;

  use super::*;
  use crate::metadata::TaskProfile;
  use crate::reply_order::received_by_finished_turns;
  use crate::task_tree::tests::{create_node, make_store};

  fn write_run(store: &Store, session_id: &str, run_id: &str, kind: &str) {
    let path = store.run_metadata_path(session_id, run_id);
    std::fs::create_dir_all(path.parent().expect("run directory")).expect("run directory");
    let run = json!({
      "id": run_id,
      "session_id": session_id,
      "kind": kind,
      "input_event_ids": [format!("{run_id}-input")],
      "started_at": "2026-11-02T08:20:00Z",
    });
    std::fs::write(&path, run.to_string()).expect("run record");
  }

  /// The two events that end a manager turn, as the log of `session_id` holds them.
  async fn end_turn(store: &Store, session_id: &str, run_id: &str) {
    for event in [
      json!({"type": MASTER_DONE, "run_id": run_id}),
      json!({"type": RUN_FINISHED, "run_id": run_id, "outcome": "success"}),
    ] {
      store.append_chat_event(session_id, event).await.expect("the event appends");
    }
  }

  async fn finish_turn(store: &Store, session_id: &str, run_id: &str) {
    write_run(store, session_id, run_id, "manager_turn");
    end_turn(store, session_id, run_id).await;
  }

  fn received(store: &Store, session_id: &str) -> StoreResult<HashSet<String>> {
    received_by_finished_turns(store, session_id, &store.load_chat_events_sync(session_id)?)
  }

  fn inputs(run_ids: &[&str]) -> HashSet<String> {
    run_ids.iter().map(|run_id| format!("{run_id}-input")).collect()
  }

  #[tokio::test]
  async fn a_clone_and_its_clone_resolve_copied_turns_in_the_sessions_that_ran_them() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let first = create_node(&store, "first", None, TaskProfile::Manager).await;
    finish_turn(&store, &first.id, "first-run").await;
    write_run(&store, &first.id, "work-run", "work");
    let work_end =
      json!({"type": RUN_FINISHED, "run_id": "work-run", "input_event_ids": ["work-event-input"]});
    store.append_chat_event(&first.id, work_end).await.unwrap();

    let second = store.fork_session(&first.id, None, None).await.unwrap();
    assert_eq!(received(&store, &second.id).unwrap(), inputs(&["first-run"]));

    finish_turn(&store, &second.id, "second-run").await;
    let third = store.fork_session(&second.id, None, None).await.unwrap();
    finish_turn(&store, &third.id, "third-run").await;

    let all = received(&store, &third.id).unwrap();
    assert_eq!(all, inputs(&["first-run", "second-run", "third-run"]));
  }

  #[tokio::test]
  async fn a_fork_cut_inside_copied_history_still_finds_the_first_writer() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let first = create_node(&store, "first", None, TaskProfile::Manager).await;
    finish_turn(&store, &first.id, "first-run").await;
    let second = store.fork_session(&first.id, None, None).await.unwrap();

    // Index 2 is the copied `run_finished`: the cut drops the second session's `clone_start`.
    let third = store.fork_session(&second.id, Some(2), None).await.unwrap();

    assert_eq!(received(&store, &third.id).unwrap(), inputs(&["first-run"]));
  }

  #[tokio::test]
  async fn clones_keep_inputs_from_a_missing_record() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let first = create_node(&store, "first", None, TaskProfile::Manager).await;
    for kind in [MASTER_DONE, RUN_FINISHED] {
      let event = json!({"type": kind, "run_id": "lost-run", "input_event_ids": [kind]});
      store.append_chat_event(&first.id, event).await.unwrap();
    }
    let second = store.fork_session(&first.id, None, None).await.unwrap();
    let third = store.fork_session(&second.id, None, None).await.unwrap();

    for session in [second, third] {
      let expected = HashSet::from([MASTER_DONE.to_string(), RUN_FINISHED.to_string()]);
      assert_eq!(received(&store, &session.id).unwrap(), expected);
    }
  }
}
