use super::*;
use crate::StoreError;
use crate::event_state::{LINE_INDEX_STRIDE, LineIndex, TAIL_WINDOW_SIZE};
use crate::events_lines::{
  MAX_COUNT_CORES, count_lines_in_ranges, parse_live_lines, raw_line_spans, read_ndjson_tail_lines,
  read_ndjson_tail_lines_from_step,
};
use crate::read_memos::file_signature;
use crate::store::test_support::make_test_store;
use memchr::memchr_iter;
use serde_json::json;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

/// A missing metadata.json has no archive, so its offset is 0. One that exists but cannot be parsed fails the read: a
/// fold without its archive would answer a different history.
#[test]
fn an_unparseable_metadata_file_fails_the_archive_offset_read_and_a_missing_one_has_offset_zero() {
  let (_home, store) = make_test_store();
  assert_eq!(
    store.read_archive_offset("synthetic").unwrap(),
    0,
    "a missing metadata.json has no archive"
  );

  let path = store.metadata_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, "{\"archive_offset\": 3, ").unwrap();
  store.read_archive_offset("synthetic").unwrap_err();
}

#[test]
fn archive_path_uses_the_cutoff_iso_week() {
  let value = UtcDateTime::parse("2021-01-01T12:00:00Z").unwrap();
  let (year, week, _) = value.into_inner().date().to_iso_week_date();
  assert_eq!((year, week), (2020, 53));
}

#[test]
fn raw_line_spans_split_on_lf_only() {
  assert_eq!(raw_line_spans(b"a\nb\rc\r\nd"), (vec![(0, 1), (2, 6), (7, 8)], false));
  assert_eq!(raw_line_spans(b"a\nb\n"), (vec![(0, 1), (2, 3)], true));
  assert_eq!(
    raw_line_spans(b"a\r\nb\r"),
    (vec![(0, 2), (3, 5)], false),
    "a lone CR is line content"
  );
  assert_eq!(raw_line_spans(b""), (Vec::<(usize, usize)>::new(), true));
}

#[test]
fn live_lines_split_on_lf_and_keep_a_slot_for_every_line() {
  let contents = |bytes: &[u8]| -> Vec<String> {
    parse_live_lines(bytes)
      .iter()
      .map(|event| {
        event
          .as_ref()
          .and_then(|event| event.get("content"))
          .and_then(CompactValue::as_str)
          .unwrap_or_default()
          .to_string()
      })
      .collect()
  };
  assert_eq!(
    contents(b"{\"content\":\"a\"}\n{\"content\":\"b\"}\n{\"content\":\"c\"}"),
    ["a", "b", "c"]
  );
  assert_eq!(
    contents(b"{\"content\":\"a\"}\r\n{\"content\":\"b\"}\n"),
    ["a", "b"],
    "a CR before LF is trailing whitespace"
  );
  assert_eq!(
    contents(b"{\"content\":\"a\"}\r{\"content\":\"b\"}"),
    [""],
    "a lone CR is line content, not a boundary"
  );
  assert_eq!(
    contents(b"\n\n{\"content\":\"x\"}\n"),
    ["", "", "x"],
    "blank lines stay as skipped slots"
  );
  assert_eq!(
    contents(b"{\"content\":\"a\"}\n"),
    ["a"],
    "a trailing terminator opens no extra line"
  );
  assert_eq!(
    contents(b"{\"content\": \"\xff\"}"),
    ["\u{fffd}"],
    "invalid UTF-8 repairs to U+FFFD inside the line"
  );
}

#[test]
fn reverse_fact_walk_counts_only_the_mapped_span_through_the_newest_fact() {
  let home = tempfile::tempdir().unwrap();
  let path = home.path().join("chat_events.jsonl");
  let mut raw = String::new();
  for index in 0..2000 {
    raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"synthetic padding {index}\"}}\n"));
  }
  let fact_start = raw.len();
  raw.push_str("{\"type\":\"task_closed\",\"outcome\":\"completed\"}\n");
  std::fs::write(&path, &raw).unwrap();
  let mut visits = 0;

  let (state, mapped_bytes) =
    visit_file_facts_from_end_with_span(&path, raw.len() as u64, &["task_closed"], &mut |event| {
      visits += 1;
      event.get("outcome").and_then(CompactValue::as_str).map(str::to_string)
    })
    .unwrap();

  assert_eq!(state.as_deref(), Some("completed"));
  assert_eq!(visits, 1, "the newest lifecycle fact ends the walk");
  assert_eq!(mapped_bytes, mapped_span(raw.len(), fact_start - 1, raw.len()));
  assert!(mapped_bytes <= fsutil::page_bytes() as usize);
  assert!(mapped_bytes * 20 < raw.len(), "older padding stays outside the mapped span");
}

#[test]
fn reverse_fact_walk_counts_pages_crossed_by_a_long_trailing_line() {
  let home = tempfile::tempdir().unwrap();
  let path = home.path().join("chat_events.jsonl");
  let page_bytes = fsutil::page_bytes() as usize;
  let mut raw = String::new();
  for index in 0..2000 {
    raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"synthetic padding {index}\"}}\n"));
  }
  let fact_start = raw.len();
  raw.push_str("{\"type\":\"task_closed\",\"outcome\":\"cancelled\"}\n");
  raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"{}\"}}\n", "x".repeat(3 * page_bytes)));
  std::fs::write(&path, &raw).unwrap();
  let mut visits = 0;

  let (state, mapped_bytes) =
    visit_file_facts_from_end_with_span(&path, raw.len() as u64, &["task_closed"], &mut |event| {
      visits += 1;
      event.get("outcome").and_then(CompactValue::as_str).map(str::to_string)
    })
    .unwrap();

  assert_eq!(state.as_deref(), Some("cancelled"));
  assert_eq!(visits, 1, "the walk stops after finding the older lifecycle fact");
  assert_eq!(mapped_bytes, mapped_span(raw.len(), fact_start - 1, raw.len()));
  assert!(mapped_bytes > 3 * page_bytes, "the entire long line's pages are touched");
  assert!(mapped_bytes * 4 < raw.len(), "older padding stays outside the mapped span");
}

#[tokio::test]
async fn event_count_tail_and_global_range_reads_agree() {
  let (_home, store) = make_test_store();
  let mut expected = Vec::new();
  for index in 0..5 {
    expected.push(
      store
        .append_chat_event("synthetic", json!({"type": "user", "content": index}))
        .await
        .unwrap(),
    );
  }

  assert_eq!(store.get_chat_event_count_sync("synthetic").unwrap(), expected.len());
  let (tail, total, has_more) = store.load_chat_events_tail("synthetic", 2).unwrap();
  assert_eq!(tail, expected[3..]);
  assert_eq!(total, 5);
  assert!(has_more);

  let (range, has_earlier) = store.load_chat_events_range_indexed("synthetic", 1, 4).unwrap();
  assert_eq!(range, expected[1..4]);
  assert!(has_earlier);
  let (full, has_earlier) = store.load_chat_events_range_indexed("synthetic", 0, 5).unwrap();
  assert_eq!(full, expected);
  assert!(!has_earlier);

  // The plain range returns the stored form: the same events with no index stamp.
  let stored: Vec<_> = expected
    .iter()
    .map(|event| {
      let mut event = event.clone();
      event.remove(event_types::EVENT_INDEX);
      event
    })
    .collect();
  let (plain, _) = store.load_chat_events_range("synthetic", 0, 5).unwrap();
  assert_eq!(plain, stored);
}

#[tokio::test]
async fn event_cache_generation_keeps_identity_on_append_and_changes_after_clear() {
  let (_home, store) = make_test_store();
  let path = store.chat_events_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, b"{\"id\":\"event-a\",\"type\":\"user\"}\n").unwrap();
  let (initial_generation, initial_identity, initial_events) =
    store.live_events_with_generation("synthetic").unwrap();
  assert_eq!(initial_events.len(), 1);

  store.append_chat_event("synthetic", json!({"id": "event-b", "type": "user"})).await.unwrap();
  let (append_generation, append_identity, appended_events) =
    store.live_events_with_generation("synthetic").unwrap();
  assert_eq!(
    append_generation, initial_generation,
    "append preserves the Python event-list identity"
  );
  assert!(
    Arc::ptr_eq(&append_identity, &initial_identity),
    "append preserves the event-list memo key"
  );
  assert_eq!(appended_events.len(), 2);

  store.clear_chat_events_cache("synthetic");
  let (replacement_generation, replacement_identity, replacement_events) =
    store.live_events_with_generation("synthetic").unwrap();
  assert_ne!(
    replacement_generation, append_generation,
    "cache replacement gives the Python-style new list identity"
  );
  assert!(
    !Arc::ptr_eq(&replacement_identity, &append_identity),
    "replacement changes the event-list memo key"
  );
  assert_eq!(replacement_events.len(), 2);
}

#[tokio::test]
async fn an_appended_status_click_marks_its_row_for_a_fresh_sidebar_probe() {
  let (_home, store) = make_test_store();
  store
    .append_chat_event("synthetic", json!({"type": "user", "content": "an ordinary message"}))
    .await
    .unwrap();
  assert!(
    !crate::sidebar_state::is_dirty("synthetic"),
    "an ordinary message leaves the row where it is"
  );
  store
    .append_chat_event(
      "synthetic",
      json!({"type": "user", "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done"}),
    )
    .await
    .unwrap();
  assert!(crate::sidebar_state::is_dirty("synthetic"), "a click moves the row's waiting flag");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_read_of_one_session_does_not_block_another_sessions_append() {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  let (entered_tx, entered_rx) = mpsc::channel();
  let (release_tx, release_rx) = mpsc::channel();
  let release_rx = Arc::new(Mutex::new(release_rx));
  *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
    entered_tx.send(()).unwrap();
    release_rx.lock().unwrap().recv().unwrap();
  }));

  let reader_store = Arc::clone(&store);
  let reader =
    tokio::task::spawn_blocking(move || reader_store.load_chat_events_shared_sync("synthetic-a"));
  let entered = entered_rx.recv_timeout(Duration::from_secs(1)).is_ok();
  if !entered {
    let _ = release_tx.send(());
    reader.await.unwrap().unwrap();
    panic!("cold read did not reach its file-read hook");
  }

  let append_store = Arc::clone(&store);
  let mut append = tokio::spawn(async move {
    append_store.append_chat_event("synthetic-b", json!({"id": "event-b", "type": "user"})).await
  });
  let append_result = tokio::time::timeout(Duration::from_secs(1), &mut append).await;
  let appended_while_read_held = append_result.is_ok();
  release_tx.send(()).unwrap();
  reader.await.unwrap().unwrap();
  let appended = match append_result {
    Ok(result) => result.unwrap().unwrap(),
    Err(_) => append.await.unwrap().unwrap(),
  };

  assert!(appended_while_read_held, "session B append waited for session A file read");
  assert_eq!(appended["id"].as_str(), Some("event-b"));
}

/// A log read blocks in a file read for seconds on a loaded host. On the runtime's only worker it must not stop other
/// tasks: the worker holds the timer and socket driver, so the whole server would stop answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_log_read_on_a_worker_leaves_the_runtime_running_other_tasks() {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
  let entered_tx = Mutex::new(Some(entered_tx));
  let (release_tx, release_rx) = mpsc::channel();
  let release_rx = Mutex::new(release_rx);
  let released = Arc::new(Mutex::new(None));
  let seen = Arc::clone(&released);
  *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
    entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
    *seen.lock().unwrap() =
      Some(release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5)).is_ok());
  }));
  let other = tokio::spawn(async move {
    entered_rx.await.unwrap();
    let _ = release_tx.send(());
  });
  let reader =
    tokio::spawn(async move { store.load_chat_events_shared_sync("synthetic-a").map(|_| ()) });
  reader.await.unwrap().unwrap();
  other.await.unwrap();
  assert_eq!(
    *released.lock().unwrap(),
    Some(true),
    "a second task ran while the read held the only worker's task"
  );
}

/// A session open names the time its status read waits for the cache lock.
#[test]
fn a_status_read_records_its_wait_for_the_session_cache_lock() {
  let (_home, store) = make_test_store();
  let session_id = "synthetic-lock-wait";
  let cache_entry = store.events_cache_entry(session_id);
  std::thread::scope(|scope| {
    let held = cache_entry.lock().unwrap();
    let reader = scope
      .spawn(|| crate::request_probe::collect(|| store.live_history(session_id).map(|_| ())).1);
    std::thread::sleep(Duration::from_millis(50));
    drop(held);
    assert!(reader.join().unwrap().status_lock_wait.is_some());
  });
}

/// An archive parse of a long history takes seconds. A status read asks for the session's live history, which must not
/// wait for that parse.
#[test]
fn a_status_read_does_not_wait_for_an_archive_parse() {
  type Read = fn(&Store, &str);
  let reads: [(&str, Read); 3] = [
    ("shared facts", |store, id| {
      store.load_all_facts_shared_sync(id).unwrap();
    }),
    ("facts view", |store, id| {
      store.load_all_facts_view_sync(id).unwrap();
    }),
    // The stray line makes the typed scan fall back to the full archive parse, which runs the hook.
    ("typed view", |store, id| {
      store.load_typed_facts_view_sync(id, &["user"]).unwrap();
    }),
  ];
  for (name, read) in reads {
    let (_home, store) = make_test_store();
    let session_id = "synthetic-archived";
    let live = store.chat_events_path(session_id);
    let archives = crate::layout::archives_dir(&store.session_dir(session_id));
    std::fs::create_dir_all(&archives).unwrap();
    std::fs::write(&live, "{\"id\": \"live\", \"type\": \"user\"}\n").unwrap();
    std::fs::write(
      archives.join("chat_events.2026-W01.jsonl"),
      "{\"id\": \"old\", \"type\": \"user\"}\nnot json\n{\"id\": \"later\", \"type\": \"user\"}\n",
    )
    .unwrap();
    let mut meta =
      SessionMetadata::new(session_id, "archived", crate::metadata::TaskProfile::Manager);
    meta.archive_offset = 1;
    std::fs::write(store.metadata_path(session_id), meta.to_json_string(&[], true)).unwrap();
    store.load_chat_events_shared_sync(session_id).unwrap();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
      entered_tx.send(()).unwrap();
      release_rx.lock().unwrap().recv().unwrap();
    }));
    let (status_tx, status_rx) = mpsc::channel();
    std::thread::scope(|scope| {
      scope.spawn(|| read(&store, session_id));
      entered_rx.recv_timeout(Duration::from_secs(5)).expect("the read parses the archive");
      scope.spawn(|| status_tx.send(store.live_history(session_id).map(|_| ())).unwrap());
      let status = status_rx.recv_timeout(Duration::from_secs(2));
      release_tx.send(()).unwrap();
      status.unwrap_or_else(|_| panic!("{name}: the status read waited for the parse")).unwrap();
    });
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_events_fill_on_a_thread_keeps_an_append_exactly_once() {
  for append_first in [true, false] {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let session_id = "synthetic-cold-fill";
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"id\": \"seed\", \"type\": \"user\"}\n").unwrap();
    let event = json!({"id": "appended", "type": "user"});
    if append_first {
      store.append_chat_event(session_id, event).await.unwrap();
    } else {
      let (entered_tx, entered_rx) = mpsc::channel();
      let (release_tx, release_rx) = mpsc::channel();
      let release_rx = Arc::new(Mutex::new(release_rx));
      *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
      }));
      let reader_store = Arc::clone(&store);
      let reader = tokio::task::spawn_blocking(move || {
        reader_store.load_chat_events_shared_sync(session_id).map(|_| ())
      });
      assert!(
        entered_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "the cold fill reaches its file read"
      );
      let append_store = Arc::clone(&store);
      let append =
        tokio::spawn(async move { append_store.append_chat_event(session_id, event).await });
      tokio::time::sleep(Duration::from_millis(20)).await;
      release_tx.send(()).unwrap();
      reader.await.unwrap().unwrap();
      append.await.unwrap().unwrap();
      *store.event_read_hook.lock().unwrap() = None;
    }

    let file_ids: Vec<String> = std::fs::read_to_string(&path)
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
      .collect();
    let cached = store.load_chat_events_shared_sync(session_id).unwrap();
    let cached_ids: Vec<String> = cached
      .iter()
      .map(|event| event.get("id").and_then(CompactValue::as_str).unwrap().to_string())
      .collect();
    assert_eq!(cached_ids, file_ids, "append_first={append_first}");
    assert_eq!(store.events_cache_totals(), (1, 2), "append_first={append_first}");
  }
}

/// A read hook that reports each log read and holds it until the returned sender releases one.
fn hold_log_reads(store: &Store) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
  let (entered_tx, entered_rx) = mpsc::channel();
  let (release_tx, release_rx) = mpsc::channel::<()>();
  let release_rx = Mutex::new(release_rx);
  *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
    entered_tx.send(()).unwrap();
    let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
  }));
  (entered_rx, release_tx)
}

fn line_ids(path: &std::path::Path) -> Vec<String> {
  std::fs::read_to_string(path)
    .unwrap()
    .lines()
    .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
    .collect()
}

fn cached_ids(store: &Store, session_id: &str) -> Vec<String> {
  let events = store.cached_chat_events(session_id).expect("the load published the cache");
  events
    .iter()
    .map(|event| event.get("id").and_then(CompactValue::as_str).unwrap().to_string())
    .collect()
}

/// A whole-log read of a long log takes a minute on a loaded host. An append to that session and the control-lock
/// writes queued behind it finish while the read runs, and the cache then holds each line of the file once. The log
/// ends without a newline in one case, where the append writes the separator first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn appends_do_not_wait_for_a_whole_log_read_and_land_once_in_the_cache() {
  for seed in ["{\"id\": \"seed\"}\n", "{\"id\": \"seed\"}"] {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let path = store.chat_events_path("synthetic-slow");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, seed).unwrap();
    let (entered, release) = hold_log_reads(&store);
    let reader_store = Arc::clone(&store);
    let reader = tokio::task::spawn_blocking(move || {
      reader_store
        .load_chat_events_shared_with_extent_sync("synthetic-slow")
        .map(|(_, extent)| extent)
    });
    entered.recv_timeout(Duration::from_secs(5)).expect("the read starts");

    let writer = Arc::clone(&store);
    let writes = tokio::spawn(async move {
      for (session, id) in
        [("synthetic-slow", "first"), ("synthetic-other", "other"), ("synthetic-slow", "second")]
      {
        let guard = writer.control_lock().await;
        writer
          .persist_and_broadcast_locked(&guard, session, json!({"id": id, "type": "user"}))
          .await
          .unwrap();
        guard.release().await.unwrap();
      }
    });
    tokio::time::timeout(Duration::from_secs(1), writes)
      .await
      .expect("the writes waited for the read")
      .unwrap();
    release.send(()).unwrap();

    assert_eq!(reader.await.unwrap().unwrap(), 3, "seed={seed:?}");
    assert_eq!(cached_ids(&store, "synthetic-slow"), line_ids(&path), "seed={seed:?}");
    assert_eq!(store.get_chat_event_count_sync("synthetic-slow").unwrap(), 3);
  }
}

/// A log replaced while a load parses it is read again, so the cache never holds the replaced lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_reads_again_when_the_log_was_replaced_under_it() {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  let path = store.chat_events_path("synthetic-replaced");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, "{\"id\": \"old\"}\n").unwrap();
  let (entered, release) = hold_log_reads(&store);
  let reader_store = Arc::clone(&store);
  let reader = tokio::task::spawn_blocking(move || {
    reader_store.load_chat_events_shared_sync("synthetic-replaced").map(|_| ())
  });
  entered.recv_timeout(Duration::from_secs(5)).expect("the read starts");
  charliebot_core::fsutil::atomic_write_text(&path, "{\"id\": \"new\"}\n").unwrap();
  release.send(()).unwrap();
  entered.recv_timeout(Duration::from_secs(5)).expect("the load reads the new log");
  release.send(()).unwrap();
  reader.await.unwrap().unwrap();

  assert_eq!(cached_ids(&store, "synthetic-replaced"), ["new"]);
}

#[tokio::test]
async fn shared_reads_reuse_the_snapshot_until_append() {
  let (_home, store) = make_test_store();
  store
    .append_chat_event("synthetic-shared", json!({"id": "first", "type": "user"}))
    .await
    .unwrap();

  let first = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
  let second = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
  assert!(Arc::ptr_eq(&first, &second));

  store
    .append_chat_event("synthetic-shared", json!({"id": "second", "type": "user"}))
    .await
    .unwrap();
  let appended = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
  assert!(!Arc::ptr_eq(&first, &appended));
  assert_eq!(first.len(), 1);
  assert_eq!(appended.last().unwrap()["id"].as_str(), Some("second"));
}

#[tokio::test]
async fn cancelled_archive_read_checks_lines_and_does_not_memoize_a_prefix() {
  let (_home, store) = make_test_store();
  let session_id = "synthetic-cancelled-archive";
  let archive_path = store
    .chat_events_path(session_id)
    .parent()
    .unwrap()
    .join("archives")
    .join("chat_events.2026-W01.jsonl");
  fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
  fs::write(&archive_path, b"{\"id\":\"first\"}\n{\"id\":\"second\"}\n{\"id\":\"third\"}\n")
    .unwrap();

  let mut checks = 0;
  let interrupted = store
    .load_archive_range_until(session_id, 0, 3, &mut || {
      checks += 1;
      checks == 6
    })
    .unwrap();
  assert!(interrupted.is_none(), "the archive range stops before returning a parsed prefix");
  assert_eq!(checks, 6, "the archive reader checks cancellation between physical event lines");
  assert_eq!(
    store.event_read_caches.lock().unwrap().archive_file_reads,
    1,
    "the interrupted file was opened once and its partial events were not cached"
  );

  let complete = store.load_archive_range(session_id, 0, 3).unwrap();
  assert_eq!(
    complete.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
    ["first", "second", "third"]
  );
  assert_eq!(
    store.event_read_caches.lock().unwrap().archive_file_reads,
    2,
    "the uncached file was read again"
  );
}

/// The `\n`-separated segments of `bytes`, as `slice::split` yields them. memchr finds the newlines, because a
/// per-byte `split` is slow in the unoptimized test build.
fn newline_segments(bytes: &[u8]) -> Vec<&[u8]> {
  let mut segments = Vec::new();
  let mut start = 0;
  for index in memchr_iter(b'\n', bytes) {
    segments.push(&bytes[start..index]);
    start = index + 1;
  }
  segments.push(&bytes[start..]);
  segments
}

/// Reference implementation used to check that returned tail lines keep their existing content.
fn read_ndjson_tail_lines_before(
  path: &Path,
  file_size: u64,
  take: usize,
) -> StoreResult<(Vec<Vec<u8>>, usize)> {
  let mut file = fs::File::open(path)
    .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut tail_bytes_read = 0;
  if file_size > TAIL_WINDOW_SIZE as u64 {
    let start = file_size - TAIL_WINDOW_SIZE as u64;
    file
      .seek(SeekFrom::Start(start))
      .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut window = Vec::with_capacity(TAIL_WINDOW_SIZE);
    file
      .read_to_end(&mut window)
      .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    tail_bytes_read = window.len();
    let mut lines: Vec<&[u8]> = newline_segments(&window).into_iter().skip(1).collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
      lines.pop();
    }
    let nonblank: Vec<&[u8]> =
      lines.into_iter().filter(|line| !line.iter().all(u8::is_ascii_whitespace)).collect();
    if nonblank.len() >= take {
      return Ok((
        nonblank[nonblank.len() - take..].iter().map(|line| line.to_vec()).collect(),
        window.len(),
      ));
    }
  }
  file
    .seek(SeekFrom::Start(0))
    .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut bytes = Vec::new();
  file
    .read_to_end(&mut bytes)
    .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut lines = newline_segments(&bytes);
  if bytes.ends_with(b"\n") {
    lines.pop();
  }
  let nonblank: Vec<&[u8]> =
    lines.into_iter().filter(|line| !line.iter().all(u8::is_ascii_whitespace)).collect();
  let start = nonblank.len().saturating_sub(take);
  Ok((nonblank[start..].iter().map(|line| line.to_vec()).collect(), tail_bytes_read + bytes.len()))
}

fn xorshift(state: &mut u64) -> u64 {
  *state ^= *state << 13;
  *state ^= *state >> 7;
  *state ^= *state << 17;
  *state
}

#[test]
fn tail_lines_equal_the_previous_read_on_edge_cases_at_every_take_and_step() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("events.jsonl");
  let long = "x".repeat(3_000);
  let cases: Vec<Vec<u8>> = vec![
    b"".to_vec(),
    b"{\"id\":1}".to_vec(),
    b"{\"id\":1}\n".to_vec(),
    b"\n\n".to_vec(),
    b"  \n\t\n\r\n".to_vec(),
    b"a\n\n  \r\n\t\nb\n".to_vec(),
    b"a\r\nb\r\nc\r\n".to_vec(),
    b"a\rb\nc\rd".to_vec(),
    format!("{long}\n{long}\nlast\n").into_bytes(),
    format!("first\n{long}\n  \n").into_bytes(),
    format!("first\n{long}").into_bytes(),
  ];
  for case in &cases {
    fs::write(&path, case).unwrap();
    let segments = case.split(|byte| *byte == b'\n').count();
    for take in 0..=segments + 1 {
      let expected = read_ndjson_tail_lines_before(&path, case.len() as u64, take).unwrap().0;
      for step in [1, 2, 3, 5, 16, 64, TAIL_WINDOW_SIZE] {
        let actual = read_ndjson_tail_lines_from_step(&path, take, step).unwrap().0;
        assert_eq!(
          actual,
          expected,
          "take {take}, first step {step}, log {:?}",
          String::from_utf8_lossy(case)
        );
      }
    }
  }
}

#[test]
fn tail_lines_equal_the_previous_read_on_random_logs() {
  const ALPHABET: &[u8] = b"ax \t\r\n\n\n";
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("events.jsonl");
  let mut state = 0x9e37_79b9_7f4a_7c15_u64;
  // Each take and first step opens the log once, so eight seeded logs keep this unit test well under its bound.
  for _ in 0..8 {
    let target = xorshift(&mut state) as usize % 240;
    let mut log = Vec::new();
    while log.len() < target {
      if xorshift(&mut state).is_multiple_of(25) {
        log.extend(std::iter::repeat_n(b'x', xorshift(&mut state) as usize % 120));
      } else {
        log.push(ALPHABET[xorshift(&mut state) as usize % ALPHABET.len()]);
      }
    }
    fs::write(&path, &log).unwrap();
    let segments = log.split(|byte| *byte == b'\n').count();
    for take in 0..=segments + 1 {
      let expected = read_ndjson_tail_lines_before(&path, log.len() as u64, take).unwrap().0;
      for step in [1, 2, 3, 7, 16, 64, 200, TAIL_WINDOW_SIZE] {
        let actual = read_ndjson_tail_lines_from_step(&path, take, step).unwrap().0;
        assert_eq!(
          actual,
          expected,
          "take {take}, first step {step}, log {:?}",
          String::from_utf8_lossy(&log)
        );
      }
    }
  }
}

#[test]
fn tail_lines_equal_the_previous_read_past_the_window() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("events.jsonl");
  // One line longer than the read window starts before the window, so the first window holds only the tail lines.
  // Each take past them steps back across that line, and the takes of 41 and up read past the window.
  let mut log = String::new();
  for index in 0..5_000 {
    log.push_str(&format!("{{\"id\":{index}}}\n"));
  }
  log.push_str(&format!("{}\n", "L".repeat(TAIL_WINDOW_SIZE + 1)));
  for index in 0..40 {
    log.push_str(&format!("{{\"id\":\"tail-{index}\"}}\n\n"));
  }
  assert!(log.len() > TAIL_WINDOW_SIZE, "the fixture must be larger than the read window");
  fs::write(&path, &log).unwrap();
  for take in [1, 2, 7, 40, 41, 5_000, 13_000] {
    let expected = read_ndjson_tail_lines_before(&path, log.len() as u64, take).unwrap().0;
    assert_eq!(read_ndjson_tail_lines(&path, take).unwrap().0, expected, "take {take}");
  }
}

#[test]
fn tail_read_stops_at_one_window_for_short_lines_and_at_the_lines_it_needs_for_long_ones() {
  let dir = tempfile::tempdir().unwrap();
  let short_path = dir.path().join("short.jsonl");
  let short_line = format!("{{\"id\":\"{}\"}}\n", "s".repeat(40));
  fs::write(&short_path, short_line.repeat(40_000)).unwrap();
  let (lines, bytes_read) = read_ndjson_tail_lines(&short_path, 10).unwrap();
  assert_eq!(lines.len(), 10);
  assert_eq!(bytes_read, TAIL_WINDOW_SIZE);

  let big = "b".repeat(300 * 1024);
  let long_path = dir.path().join("long.jsonl");
  let mut log = short_line.repeat(40_000);
  for _ in 0..3 {
    log.push_str(&big);
    log.push('\n');
  }
  fs::write(&long_path, &log).unwrap();
  let (lines, bytes_read) = read_ndjson_tail_lines(&long_path, 2).unwrap();
  assert_eq!(lines, vec![big.as_bytes().to_vec(), big.as_bytes().to_vec()]);
  // The two returned lines span `span` bytes to the end of the log. The steps double, so the read stays under twice
  // the span plus one window, and well short of the whole log.
  let span = 2 * (big.len() as u64 + 1);
  assert!(bytes_read as u64 <= 2 * (span + TAIL_WINDOW_SIZE as u64), "read {bytes_read} bytes");
  assert!(
    (bytes_read as u64) < log.len() as u64,
    "the read stays short of the whole {} B log",
    log.len()
  );
}

mod parity {
  use super::*;
  use crate::hooks::EmptyRuntimeEventHooks;
  use crate::metadata::TaskProfile;
  use crate::read_memos::{clock_ns, pinned_clock};
  use crate::store::test_support::{BindingMover, SequenceArchive};
  use crate::{
    AccountLabelKeeper, AnchorFieldReconciler, SequenceListingFields, StoreHooks, StoreResult,
  };
  use charliebot_core::config::ConfigSchema;
  use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
  use serde_json::{Map, json};
  use std::collections::HashMap;
  use std::fs::{FileTimes, OpenOptions};
  use std::io::Write;
  use std::sync::Arc;
  use std::time::SystemTime;

  struct Labels;
  impl AccountLabelKeeper for Labels {
    fn record_account_label(
      &self,
      meta: &mut SessionMetadata,
      label: Option<&str>,
    ) -> StoreResult<bool> {
      let value = label.map_or(Value::Null, |label| Value::String(label.to_string()));
      if meta.extra("claude_account") == Some(&value) {
        return Ok(false);
      }
      meta.set_extra("claude_account", value);
      Ok(true)
    }

    fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
      meta.extra("claude_account").and_then(Value::as_str).map(str::to_string)
    }
  }

  struct Anchors;
  impl AnchorFieldReconciler for Anchors {
    fn reconcile(
      &self,
      disk: &SessionMetadata,
      attempted: &mut SessionMetadata,
    ) -> StoreResult<()> {
      attempted.cc_session_id.clone_from(&disk.cc_session_id);
      attempted.native_backend.clone_from(&disk.native_backend);
      Ok(())
    }
  }

  struct Listing;
  impl SequenceListingFields for Listing {
    fn owns_session(&self, _meta: &SessionMetadata) -> bool {
      false
    }
    fn listing_fields(
      &self,
      _: &[String],
      _: UtcDateTime,
    ) -> StoreResult<HashMap<String, Map<String, Value>>> {
      Ok(HashMap::new())
    }
    fn sequence_subtree_roots(
      &self,
      _: &[Arc<SessionMetadata>],
    ) -> StoreResult<HashMap<String, String>> {
      Ok(HashMap::new())
    }
    fn view_subtree_roots(
      &self,
      _: &[Arc<SessionMetadata>],
    ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
      Ok(HashMap::new())
    }
  }

  fn test_store(home: &Path) -> Store {
    let cfg = charliebot_core::config::load_config(home, &ConfigSchema::default()).unwrap();
    Store::new(
      cfg,
      vec![MetadataSlot {
        owner: "probe",
        on: MetadataFile::Session,
        after: Some("group"),
        fields: vec![SlotField { name: "probe_note", default: Value::Null }],
      }],
      StoreHooks {
        account_labels: Some(Arc::new(Labels)),
        anchor_reconciler: Some(Arc::new(Anchors)),
        sequence_listing: Some(Arc::new(Listing)),
        runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
        sequence_archive: Some(Arc::new(SequenceArchive)),
        sequence_binding_mover: Some(Arc::new(BindingMover)),
      },
    )
    .unwrap()
  }

  fn seed_metadata(store: &Store, session_id: &str) {
    let meta = SessionMetadata::new(session_id, "seed", TaskProfile::Manager);
    let path = store.metadata_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, meta.to_json_string(&store.slots, true)).unwrap();
  }

  /// Age a fixture a minute back, so the memos keep its signature. A fixture written in the current clock tick is not
  /// memoized, so a test that asserts a memo hit on it ages it first.
  fn settle(path: &Path) {
    let settled = SystemTime::now() - Duration::from_secs(60);
    std::fs::File::open(path).unwrap().set_times(FileTimes::new().set_modified(settled)).unwrap();
  }

  /// Stamp a fixture with a mtime a minute ahead of the clock. No memo settles that signature, however long the test
  /// takes before its first read, so the same-tick rewrite keeps a signature the base memo would have served.
  fn stamp_ahead_of_the_clock(path: &Path) {
    let ahead = SystemTime::now() + Duration::from_secs(60);
    std::fs::File::open(path).unwrap().set_times(FileTimes::new().set_modified(ahead)).unwrap();
  }

  fn ids(events: &[ChatEvent]) -> Vec<String> {
    events.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect()
  }

  fn shared_ids(events: &[SharedChatEvent]) -> Vec<String> {
    events.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect()
  }

  /// The old head lands in a weekly archive file, the live file keeps the retained tail, the
  /// offset advances, and the next append continues the global numbering.
  #[tokio::test]
  async fn archiving_the_old_head_advances_the_offset_and_continues_global_indexes() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = String::new();
    for index in 0..6 {
      body.push_str(&format!(
        "{{\"id\": \"old-{index}\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}}\n"
      ));
    }
    for index in 0..3 {
      body.push_str(&format!(
        "{{\"id\": \"new-{index}\", \"timestamp\": \"2025-02-05T00:00:0{}+00:00\"}}\n",
        index
      ));
    }
    std::fs::write(&path, body).unwrap();

    let archive = store
      .archive_events_before(session_id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
      .await
      .unwrap()
      .unwrap();
    assert!(archive.ends_with("chat_events.2025-W06.jsonl"), "{}", archive.display());
    let archive_text = std::fs::read_to_string(&archive).unwrap();
    let archive_ids: Vec<String> = archive_text
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
      .collect();
    assert_eq!(archive_ids, (0..6).map(|index| format!("old-{index}")).collect::<Vec<_>>());
    let live_text = std::fs::read_to_string(&path).unwrap();
    let live_ids: Vec<String> = live_text
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
      .collect();
    assert_eq!(live_ids, (0..3).map(|index| format!("new-{index}")).collect::<Vec<_>>());
    assert_eq!(store.read_metadata_fresh(session_id).unwrap().unwrap().archive_offset, 6);
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 9);
    assert_eq!(ids(&store.load_all_facts(session_id).unwrap()), {
      let mut all: Vec<String> = (0..6).map(|index| format!("old-{index}")).collect();
      all.extend((0..3).map(|index| format!("new-{index}")));
      all
    });
    let appended = store
      .append_chat_event(session_id, json!({"type": "user", "content": "after", "id": "after-1"}))
      .await
      .unwrap();
    let _ = appended;
    // Global index 9 is the first appended event after six archived rows and three retained rows.
    assert_eq!(
      store.load_chat_events_range(session_id, 9, 10).unwrap().0[0]["id"].as_str(),
      Some("after-1")
    );
  }

  /// Nothing archived, no archive file, the offset stays 0.
  #[tokio::test]
  async fn archiving_without_old_events_is_a_noop() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"id\": \"future\", \"timestamp\": \"2026-05-10T01:00:00+00:00\"}\n")
      .unwrap();
    let archive = store
      .archive_events_before(session_id, UtcDateTime::parse("2026-05-10T00:00:00Z").unwrap())
      .await
      .unwrap();
    assert!(archive.is_none());
    assert_eq!(store.read_metadata_fresh(session_id).unwrap().unwrap().archive_offset, 0);
    assert_eq!(store.load_chat_events_sync(session_id).unwrap().len(), 1);
  }

  /// Blank and malformed lines consume an index, a CRLF pair terminates one line, and the final
  /// line carries no newline.
  #[tokio::test]
  async fn range_reads_number_physical_lines_when_archive_offset_is_positive() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = String::new();
    for index in 0..6 {
      body.push_str(&format!(
        "{{\"id\": \"old-{index}\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}}\n"
      ));
    }
    std::fs::write(&path, body).unwrap();
    store
      .archive_events_before(session_id, UtcDateTime::parse("2025-02-03T00:00:00Z").unwrap())
      .await
      .unwrap();

    std::fs::write(
      &path,
      b"{\"id\": \"a0\"}\n\n{bad json\n{\"id\": \"a1\"}\r\n{\"id\": \"a2\"}\n{\"id\": \"a3\"}",
    )
    .unwrap();
    let spec: Vec<Option<&str>> = vec![Some("a0"), None, None, Some("a1"), Some("a2"), Some("a3")];
    let expected = |start: usize, end: usize| -> Vec<String> {
      spec
        .iter()
        .skip(start.max(6) - 6)
        .take(end.saturating_sub(start))
        .filter_map(|slot| *slot)
        .map(str::to_string)
        .collect()
    };
    for (start, end) in [(6usize, 7usize), (7, 9), (8, 10), (6, 10), (9, 12), (11, 15), (7, 7)] {
      let (events, has_more) = store.load_chat_events_range(session_id, start, end).unwrap();
      assert_eq!(ids(&events), expected(start, end), "window [{start}, {end})");
      assert_eq!(has_more, start > 0, "window [{start}, {end})");
    }
  }

  /// The unarchived range read numbers physical lines whether the event cache is warm or cold: a
  /// blank or malformed line consumes its index and parses to nothing either way.
  #[tokio::test]
  async fn unarchived_range_reads_number_physical_lines_warm_or_cold() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{\"id\": \"a\"}\n\n{bad\n{\"id\": \"b\"}\n{\"id\": \"c\"}").unwrap();

    let (cold, has_more) = store.load_chat_events_range(session_id, 3, 5).unwrap();
    assert_eq!(ids(&cold), vec!["b", "c"]);
    assert!(has_more);
    // The blank and the malformed line each consumed a physical index.
    let (cold_head, _) = store.load_chat_events_range(session_id, 1, 3).unwrap();
    assert!(cold_head.is_empty());

    store.load_chat_events_sync(session_id).unwrap();
    // The warm cache answers the same physical indices: line 1 is the blank, lines 2-4 the malformed
    // line and the two events.
    let (warm, _) = store.load_chat_events_range(session_id, 1, 2).unwrap();
    assert!(warm.is_empty());
    let (warm_end, _) = store.load_chat_events_range(session_id, 2, 6).unwrap();
    assert_eq!(ids(&warm_end), vec!["b", "c"]);
  }

  /// A page that ends at the log's end reads the tail window. A page far inside the log seeks to its line index. Each
  /// reads only its own lines and serves its slots in the whole-file numbering. A blank line, a malformed line and a
  /// final line without a newline each keep their index.
  #[tokio::test]
  async fn an_unarchived_page_reads_only_the_lines_it_serves() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let padding = "x".repeat(60);
    let mut body = String::new();
    let mut padded = 0usize;
    while body.len() < 3 * TAIL_WINDOW_SIZE {
      body.push_str(&format!("{{\"id\": \"e{padded}\", \"content\": \"{padding}\"}}\n"));
      padded += 1;
    }
    body.push_str("{\"id\": \"last-a\"}\n\n{bad\n{\"id\": \"last-b\"}\n{\"id\": \"last-c\"}");
    let total = padded + 5;
    std::fs::write(&path, &body).unwrap();

    // The slots the file holds, by construction: the padded ids, then the tail's five slots of which two parse to
    // nothing.
    let want = |start: usize, end: usize| -> Vec<String> {
      (start..end)
        .filter_map(|slot| match slot {
          slot if slot < padded => Some(format!("e{slot}")),
          slot if slot == padded => Some("last-a".to_string()),
          slot if slot == padded + 3 => Some("last-b".to_string()),
          slot if slot == padded + 4 => Some("last-c".to_string()),
          _ => None,
        })
        .collect()
    };
    for take in [1usize, 2, 3, 5, 40] {
      let start = total - take;
      let (events, has_more) = store.load_chat_events_range(session_id, start, total).unwrap();
      assert_eq!(ids(&events), want(start, total), "tail of {take} slots");
      assert_eq!(has_more, start > 0);
    }
    let read = lock(&store.event_read_caches, "event read cache mutex").live_range_bytes_read;
    assert!(
      read <= 5 * TAIL_WINDOW_SIZE,
      "the newest pages read {read} bytes of a {} B log",
      body.len()
    );
    let tail_reads = lock(&store.event_read_caches, "event read cache mutex").tail_window_reads;
    assert!(tail_reads > 0, "the newest pages read the tail window");

    // A range that ends before the log's end keeps the whole-file numbering.
    let (middle, _) = store.load_chat_events_range(session_id, total - 60, total - 30).unwrap();
    assert_eq!(ids(&middle), want(total - 60, total - 30));
    // A page far inside the log is outside the tail window. So the read seeks to the nearest checkpoint of its line
    // index. It reads its own lines, one line per slot, in the whole-file numbering. The read is the page plus at
    // most one stride.
    let before = lock(&store.event_read_caches, "event read cache mutex").live_range_bytes_read;
    let tail_before = lock(&store.event_read_caches, "event read cache mutex").tail_window_reads;
    let parsed_before =
      lock(&store.event_read_caches, "event read cache mutex").live_range_lines_parsed;
    let start = total / 2;
    let (deep, _) = store.load_chat_events_range(session_id, start, start + 30).unwrap();
    let caches = lock(&store.event_read_caches, "event read cache mutex");
    let deep_read = caches.live_range_bytes_read - before;
    let tail_reads = caches.tail_window_reads - tail_before;
    let parsed = caches.live_range_lines_parsed - parsed_before;
    drop(caches);
    assert_eq!(ids(&deep), want(start, start + 30));
    assert!(
      deep_read < (LINE_INDEX_STRIDE + 32) * 128,
      "the deep page read {deep_read} bytes of a {} B log",
      body.len()
    );
    assert_eq!(tail_reads, 0, "the deep page is outside the tail window, so its read is skipped");
    assert_eq!(parsed, 30, "the deep page parses its own lines, not the stride before them");
    // The page at the log's start is one checkpoint away from it, and it matches too.
    let (head, _) = store.load_chat_events_range(session_id, 0, 3).unwrap();
    assert_eq!(ids(&head), want(0, 3));
  }

  /// `fact_history` composition: the archived count is the total event count minus the live
  /// count. Archive files beyond that count stay unread — one stale archive row beyond the
  /// offset never reaches the facts.
  #[tokio::test]
  async fn load_all_facts_stops_reading_archives_at_the_archive_offset() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    let archive_dir = path.parent().unwrap().join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    let mut archive_body = String::new();
    for index in 0..4 {
      archive_body.push_str(&format!("{{\"id\": \"archived-{index}\"}}\n"));
    }
    std::fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), archive_body).unwrap();
    std::fs::write(&path, b"{\"id\": \"live-0\"}\n{\"id\": \"live-1\"}\n{\"id\": \"live-2\"}\n")
      .unwrap();

    let mut meta = store.read_metadata_fresh(session_id).unwrap().unwrap();
    meta.archive_offset = 2;
    let metadata_path = store.metadata_path(session_id);
    std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();

    let facts = store.load_all_facts(session_id).unwrap();
    assert_eq!(ids(&facts), ["archived-0", "archived-1", "live-0", "live-1", "live-2"]);
  }

  #[tokio::test]
  async fn history_view_chains_archived_and_live_events_without_cloning_live_values() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    let archive_dir = path.parent().unwrap().join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    std::fs::write(
      archive_dir.join("chat_events.2025-W06.jsonl"),
      b"{\"id\":\"archived-0\"}\n{\"id\":\"archived-1\"}\n",
    )
    .unwrap();
    std::fs::write(&path, b"{\"id\":\"live-0\"}\n{\"id\":\"live-1\"}\n{\"id\":\"live-2\"}\n")
      .unwrap();
    let mut meta = store.read_metadata_fresh(session_id).unwrap().unwrap();
    meta.archive_offset = 2;
    let metadata_path = store.metadata_path(session_id);
    std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();
    let before = store.history_work();

    let history = store.load_all_facts_view_sync(session_id).unwrap();

    assert_eq!(history.len(), 5);
    let event_ids = history.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(event_ids, ["archived-0", "archived-1", "live-0", "live-1", "live-2"]);
    assert_eq!(store.history_work().owned_event_clones - before.owned_event_clones, 0);
  }

  /// The count is the archive offset plus the live file's physical lines, an unterminated final
  /// line included.
  #[tokio::test]
  async fn event_count_is_the_offset_plus_physical_live_lines() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{\"id\": \"a\"}\n{bad}\n\n{\"id\": \"b\"}").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 4);
  }

  /// The count follows a line appended outside the store.
  #[tokio::test]
  async fn event_count_recounts_after_an_external_append() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    Write::write_all(&mut file, b"{\"i\": 5}\n").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 6);
  }

  /// A store append lands in its own clock tick, so the count memo keeps no entry for the signature it makes. The next
  /// count reads the log again and still returns the right total: a memo entry is kept only for a settled signature,
  /// and an unsettled one could hide a same-size rewrite in the same tick.
  ///
  /// The clock is pinned to its reading from before the append's write, so the stat after the write falls in the
  /// write's own tick whatever the thread's load. Without the pin, a thread that stalls for a settled window between
  /// the write and the stat keeps the carried count, which is still the right total (see
  /// `an_append_records_the_line_index_checkpoint_its_line_opens`).
  #[tokio::test]
  async fn event_count_after_a_store_append_in_its_tick_reads_the_log_again() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n";
    std::fs::write(&path, body).unwrap();
    settle(&path);
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
    let counted = store.event_read_caches.lock().unwrap().count_bytes_read;
    assert_eq!(counted, body.len(), "the first count reads the whole log");

    pinned_clock::pin(clock_ns());
    store
      .append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"}))
      .await
      .unwrap();
    pinned_clock::unpin();

    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 6);
    assert!(
      store.event_read_caches.lock().unwrap().count_bytes_read > counted,
      "the append's own signature is not memoized in its tick, so the count reads the log again"
    );
  }

  /// A memo entry an outside writer moved the log past is not carried forward by a later store append.
  #[tokio::test]
  async fn event_count_counts_the_file_after_an_outside_append_and_a_store_append() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    Write::write_all(&mut file, b"{\"i\": 5}\n{\"i\": 6}\n").unwrap();

    store
      .append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"}))
      .await
      .unwrap();

    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 8);
  }

  /// An appended line after a final line without a newline starts a line of its own, so the count grows.
  #[tokio::test]
  async fn event_count_grows_when_an_append_follows_an_unterminated_line() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 2);

    store
      .append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"}))
      .await
      .unwrap();

    assert_eq!(
      store.get_chat_event_count_sync(session_id).unwrap(),
      3,
      "the appended line starts after a separator"
    );
  }

  /// A writer that moves the file during the store's append leaves the count memo untended.
  #[tokio::test]
  async fn event_count_ignores_a_count_the_append_did_not_wholly_make() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
    let before = file_signature(&path).unwrap().unwrap().1;
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    Write::write_all(&mut file, b"{\"i\": 5}\n{\"i\": 6}\n").unwrap();

    store.record_appended_line_count(&path, Some(before), 10).unwrap();

    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 7);
  }

  /// The append's own line opens the index's next checkpoint, and a range that starts there reads from it.
  #[test]
  fn an_append_records_the_line_index_checkpoint_its_line_opens() {
    for terminated in [true, false] {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let mut body: String =
        (0..LINE_INDEX_STRIDE).map(|line| format!("{{\"id\": \"{line}\"}}\n")).collect();
      if !terminated {
        body.pop();
      }
      std::fs::write(&path, &body).unwrap();
      settle(&path);
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), LINE_INDEX_STRIDE);
      let before = file_signature(&path).unwrap().unwrap().1;
      let written = append_event(&path, &serde_json::json!({"id": "appended"})).unwrap();
      // The record stats the log inside the append's own clock tick, which keeps no entry. The test ages the appended
      // log, as a record that lands a tick later would find it, so the carried index is kept.
      settle(&path);

      store.record_appended_line_count(&path, Some(before), written).unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), LINE_INDEX_STRIDE + 1);
      let signature = file_signature(&path).unwrap().unwrap().1;
      let index = store.event_read_caches.lock().unwrap().count.fresh(&path, signature).unwrap();
      let separator = u64::from(!terminated);
      assert_eq!(index.checkpoints.last(), Some(&(LINE_INDEX_STRIDE, before.size + separator)));
      let (events, _) =
        store.load_chat_events_range(session_id, LINE_INDEX_STRIDE, LINE_INDEX_STRIDE + 1).unwrap();
      assert_eq!(ids(&events), vec!["appended"]);
    }
  }

  /// A range-built index can leave its last checkpoint short of a multiple of the stride. So an appended line whose
  /// own number is not a multiple still opens a checkpoint a stride after that one. Every page starts less than a
  /// stride from its checkpoint.
  #[test]
  fn an_append_opens_a_checkpoint_a_stride_after_the_last_one() {
    let mut index =
      LineIndex { count: 129, checkpoints: vec![(0, 0), (1, 1), (65, 4096), (66, 4200)] };
    index.record_append(8_192);
    index.record_append(8_300);
    index.record_append(8_400);
    assert_eq!(index.count, 132);
    let checkpoint_lines: Vec<usize> = index.checkpoints.iter().map(|(line, _)| *line).collect();
    assert_eq!(checkpoint_lines, vec![0, 1, 65, 66, 130]);
    for line in 0..index.count {
      let (checkpoint, _) = index.checkpoint_at(line);
      assert!(
        line - checkpoint < LINE_INDEX_STRIDE,
        "line {line} starts {} lines after checkpoint {checkpoint}",
        line - checkpoint
      );
    }
  }

  #[test]
  fn tail_reads_and_parses_only_its_bounded_window_then_hits_the_stat_memo() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = String::new();
    for index in 0..30_000 {
      body
        .push_str(&format!("{{\"id\": \"event-{index}\", \"content\": \"{}\"}}\n", "x".repeat(48)));
    }
    std::fs::write(&path, body).unwrap();
    settle(&path);

    let (tail, total, has_more) = store.load_chat_events_tail(session_id, 10).unwrap();
    assert_eq!(total, 30_000);
    assert!(has_more);
    assert_eq!(tail.first().unwrap()["id"].as_str(), Some("event-29990"));
    assert_eq!(tail.last().unwrap()["id"].as_str(), Some("event-29999"));
    let (bytes, parsed) = {
      let caches = store.event_read_caches.lock().unwrap();
      (caches.tail_bytes_read, caches.tail_lines_parsed)
    };
    assert!(bytes <= TAIL_WINDOW_SIZE);
    assert_eq!(parsed, 10);

    assert_eq!(store.load_chat_events_tail(session_id, 10).unwrap().0, tail);
    let caches = store.event_read_caches.lock().unwrap();
    assert_eq!(caches.tail_bytes_read, bytes);
    assert_eq!(caches.tail_lines_parsed, parsed);
  }

  #[test]
  fn first_page_after_recovery_eviction_reuses_state_and_parses_only_the_tail() {
    const EVENT_COUNT: usize = 3_000;
    const TEXT_PADDING: usize = 180;

    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let padding = "x".repeat(TEXT_PADDING);
    let mut body = String::with_capacity(EVENT_COUNT * (TEXT_PADDING + 32));
    use std::fmt::Write as _;
    for index in 0..EVENT_COUNT {
      writeln!(body, "{{\"id\":\"event-{index}\",\"text\":\"{padding}\"}}").unwrap();
    }
    std::fs::write(&path, body).unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > TAIL_WINDOW_SIZE as u64);

    store.node_facts(session_id).unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), EVENT_COUNT);
    store.evict_recovery_history(session_id);
    let reads = store.history_work().file_reads;

    let (tail, total, more) = store.load_chat_events_tail(session_id, 10).unwrap();
    assert_eq!(total, EVENT_COUNT);
    assert!(more);
    let first_tail_id = format!("event-{}", EVENT_COUNT - 10);
    assert_eq!(tail.first().unwrap()["id"].as_str(), Some(first_tail_id.as_str()));
    let (bytes, parsed) = {
      let caches = store.event_read_caches.lock().unwrap();
      (caches.tail_bytes_read, caches.tail_lines_parsed)
    };
    assert!(bytes <= TAIL_WINDOW_SIZE);
    assert_eq!(parsed, 10);

    store.node_state(session_id).unwrap();
    assert_eq!(
      store.history_work().file_reads,
      reads,
      "the sealed state answers after the first page without a full read"
    );
  }

  #[test]
  fn archive_range_reuses_file_parse_and_directory_walk_memos() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let archive_dir = store.session_dir(session_id).join("data").join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    std::fs::write(archive_dir.join("chat_events.2025-W05.jsonl"), "{\"id\": \"first\"}\n")
      .unwrap();
    std::fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), "{\"id\": \"second\"}\n")
      .unwrap();
    settle(&archive_dir.join("chat_events.2025-W05.jsonl"));
    settle(&archive_dir.join("chat_events.2025-W06.jsonl"));
    settle(&archive_dir);

    assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["first"]);
    assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["first"]);
    let caches = store.event_read_caches.lock().unwrap();
    assert_eq!(caches.archive_file_reads, 1);
    assert_eq!(caches.archive_dir_walks, 1);
  }

  /// A rename that moves an archive file within its directory, in the clock tick of the memoized listing, leaves the
  /// directory's (mtime, size) as it was. The next listing must still name the file under its new name.
  #[test]
  fn an_archive_renamed_in_the_memoized_clock_tick_is_listed_under_its_new_name() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let archive_dir = store.session_dir(session_id).join("data").join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    std::fs::write(archive_dir.join("chat_events.2025-W05.jsonl"), "{\"id\": \"first\"}\n")
      .unwrap();
    stamp_ahead_of_the_clock(&archive_dir);
    assert_eq!(store.archive_paths(session_id).unwrap().len(), 1);

    let tick = std::fs::metadata(&archive_dir).unwrap().modified().unwrap();
    std::fs::rename(
      archive_dir.join("chat_events.2025-W05.jsonl"),
      archive_dir.join("chat_events.2025-W06.jsonl"),
    )
    .unwrap();
    std::fs::File::open(&archive_dir)
      .unwrap()
      .set_times(FileTimes::new().set_modified(tick))
      .unwrap();

    let names: Vec<String> = store
      .archive_paths(session_id)
      .unwrap()
      .iter()
      .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
      .collect();
    assert_eq!(names, ["chat_events.2025-W06.jsonl"]);
  }

  /// An archive file replaced by a rename of a same-size sibling, in the clock tick of its memoized read, leaves the
  /// file's (mtime, size) as it was. The next read must return the new file's events.
  #[test]
  fn an_archive_rewritten_in_the_memoized_clock_tick_is_read_again() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let archive_dir = store.session_dir(session_id).join("data").join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    let archive = archive_dir.join("chat_events.2025-W05.jsonl");
    std::fs::write(&archive, "{\"id\": \"first\"}\n").unwrap();
    stamp_ahead_of_the_clock(&archive);
    assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["first"]);

    let tick = std::fs::metadata(&archive).unwrap().modified().unwrap();
    let sibling = archive_dir.join("rewrite.tmp");
    std::fs::write(&sibling, "{\"id\": \"other\"}\n").unwrap();
    std::fs::File::open(&sibling).unwrap().set_times(FileTimes::new().set_modified(tick)).unwrap();
    std::fs::rename(&sibling, &archive).unwrap();

    assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["other"]);
  }

  /// A live log replaced by a rename of a same-size sibling, in the clock tick of its memoized count and tail, leaves
  /// the log's (mtime, size) as it was. The next count and tail must describe the new log.
  #[test]
  fn an_event_log_rewritten_in_the_memoized_clock_tick_is_counted_again() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "a\n".repeat(12)).unwrap();
    stamp_ahead_of_the_clock(&path);
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 12);
    assert_eq!(store.load_chat_events_tail(session_id, 10).unwrap().1, 12);

    let tick = std::fs::metadata(&path).unwrap().modified().unwrap();
    let sibling = path.with_file_name("rewrite.tmp");
    std::fs::write(&sibling, "a".repeat(24)).unwrap();
    std::fs::File::open(&sibling).unwrap().set_times(FileTimes::new().set_modified(tick)).unwrap();
    std::fs::rename(&sibling, &path).unwrap();

    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 1);
    assert_eq!(store.load_chat_events_tail(session_id, 10).unwrap().1, 1);
  }

  #[test]
  fn archived_live_range_parses_only_requested_suffix_and_reuses_it() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let mut meta = SessionMetadata::new(session_id, "seed", TaskProfile::Manager);
    meta.archive_offset = 1;
    let metadata_path = store.metadata_path(session_id);
    std::fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
    std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    const EVENT_COUNT: usize = 30_000;
    let filler = format!("{{\"id\": \"earlier\", \"content\": \"{}\"}}\n", "x".repeat(48));
    let mut body = String::with_capacity(filler.len() * EVENT_COUNT);
    for _ in 0..EVENT_COUNT - 10 {
      body.push_str(&filler);
    }
    for index in EVENT_COUNT - 10..EVENT_COUNT {
      body
        .push_str(&format!("{{\"id\": \"live-{index}\", \"content\": \"{}\"}}\n", "x".repeat(48)));
    }
    std::fs::write(&path, body).unwrap();
    settle(&path);

    let (page, _) =
      store.load_chat_events_range(session_id, 1 + EVENT_COUNT - 10, 1 + EVENT_COUNT).unwrap();
    assert_eq!(ids(&page).first().unwrap(), "live-29990");
    assert_eq!(page.len(), 10);
    let (bytes, parsed) = {
      let caches = store.event_read_caches.lock().unwrap();
      (caches.live_range_bytes_read, caches.live_range_lines_parsed)
    };
    assert!(bytes <= TAIL_WINDOW_SIZE);
    assert_eq!(parsed, 10);

    assert_eq!(store.load_chat_events_range(session_id, 1 + 29_990, 1 + 30_000).unwrap().0, page);
    let caches = store.event_read_caches.lock().unwrap();
    assert_eq!(caches.live_range_bytes_read, bytes);
    assert_eq!(caches.live_range_lines_parsed, parsed);
  }

  #[test]
  fn live_range_memo_returns_the_shared_parsed_lines() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{\"id\":\"first\"}\n{\"id\":\"second\"}\n").unwrap();
    settle(&path);

    let first = store.live_range_lines(session_id, 1).unwrap().0;
    let second = store.live_range_lines(session_id, 1).unwrap().0;

    assert!(
      Arc::ptr_eq(&first, &second),
      "memo hits share the parsed suffix instead of cloning its events"
    );
  }

  #[test]
  fn physical_event_count_memo_reads_bytes_once_and_recounts_after_append() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"i\": 0}\n".repeat(10_000)).unwrap();
    settle(&path);

    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_000);
    let bytes = store.event_read_caches.lock().unwrap().count_bytes_read;
    assert!(bytes > 0);
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_000);
    assert_eq!(store.event_read_caches.lock().unwrap().count_bytes_read, bytes);

    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    Write::write_all(&mut file, b"{\"i\": 10000}\n").unwrap();
    assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_001);
    assert!(store.event_read_caches.lock().unwrap().count_bytes_read > bytes);
  }

  /// A count split across ranges is the count the whole file gives. This holds for lines that cross every range
  /// boundary, and for a final line without a newline. Every range split's checkpoints name a real line start.
  #[test]
  fn a_line_index_split_across_ranges_matches_the_whole_file() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("events.jsonl");
    let body: String = (0..10_000).map(|line| format!("{{\"i\": {line}}}\n")).collect();
    std::fs::write(&path, &body).unwrap();
    let line_starts = |bytes: &[u8]| -> Vec<u64> {
      let mut starts = vec![0u64];
      starts.extend(memchr_iter(b'\n', bytes).map(|index| u64::try_from(index).unwrap() + 1));
      starts
    };
    for ranges in [1, 2, 3, 7, MAX_COUNT_CORES] {
      let file = std::fs::File::open(&path).unwrap();
      let len = u64::try_from(body.len()).unwrap();
      let (index, read) = count_lines_in_ranges(&file, len, ranges, &path).unwrap();
      assert_eq!(index.count, 10_000, "{ranges} ranges");
      assert_eq!(read, body.len(), "{ranges} ranges");
      let starts = line_starts(body.as_bytes());
      for (line, byte) in &index.checkpoints {
        assert_eq!(starts[*line], *byte, "{ranges} ranges: line {line} starts at {byte}");
      }
      assert_eq!(index.checkpoints[0], (0, 0));
    }

    let unterminated = format!("{body}{{\"i\": 10000}}");
    std::fs::write(&path, &unterminated).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let len = u64::try_from(unterminated.len()).unwrap();
    let starts = line_starts(unterminated.as_bytes());
    for ranges in [1, 4] {
      let (index, _) = count_lines_in_ranges(&file, len, ranges, &path).unwrap();
      assert_eq!(index.count, 10_001, "{ranges} ranges");
      for (line, byte) in &index.checkpoints {
        assert_eq!(starts[*line], *byte, "{ranges} ranges: line {line} starts at {byte}");
      }
    }
  }

  /// A range that starts past the oldest event is read backwards from the newest one. It must answer the events the
  /// forward read answers, across file boundaries and lines longer than one backwards step.
  #[test]
  fn an_archive_range_read_from_the_newest_event_matches_the_read_from_the_oldest() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let archive_dir = store.session_dir(session_id).join("data").join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    let long = "x".repeat(700 * 1024);
    let ids = [["a", "b"], ["c", "d"], ["e", "f"]];
    for (week, pair) in ids.iter().enumerate() {
      let lines: String = pair
        .iter()
        .map(|id| {
          let pad = if *id == "d" { long.as_str() } else { "" };
          format!("{{\"id\":\"{id}\",\"pad\":\"{pad}\"}}\n")
        })
        .collect();
      std::fs::write(archive_dir.join(format!("chat_events.2026-W0{week}.jsonl")), lines).unwrap();
    }
    let all = shared_ids(&store.load_archive_range(session_id, 0, 6).unwrap());
    for start in 1..6 {
      for end in start + 1..=6 {
        let events = store.load_archive_range_from_newest(session_id, start, end, 6).unwrap();
        assert_eq!(shared_ids(&events), all[start..end], "[{start}, {end})");
      }
    }
  }

  /// A count after the first one reads on from where that one ended. A log that was appended to, cut back and then
  /// appended to, or replaced must count as its present content.
  #[test]
  fn a_line_count_follows_an_appended_cut_and_replaced_log() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let session_id = "synthetic-session";
    seed_metadata(&store, session_id);
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines = |prefix: &str, count: usize| -> String {
      (0..count).map(|line| format!("{{\"id\":\"{prefix}{line}\"}}\n")).collect()
    };
    let count = || store.get_chat_event_count_sync(session_id).unwrap();
    std::fs::write(&path, lines("a", 200)).unwrap();
    assert_eq!(count(), 200);
    std::fs::write(&path, lines("a", 300)).unwrap();
    assert_eq!(count(), 300, "appended");
    std::fs::write(&path, format!("{}{}", lines("a", 100), lines("long-after-the-cut-", 250)))
      .unwrap();
    assert_eq!(count(), 350, "cut back and appended");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, lines("b", 500)).unwrap();
    assert_eq!(count(), 500, "replaced");
  }
}

#[tokio::test]
async fn a_cold_input_counts_only_its_prefix_after_release() {
  let (_home, store) = make_test_store();
  let id = "synthetic-deferred";
  let path = store.chat_events_path(id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, b"{}\nmalformed").unwrap();
  let guard = store.control_lock().await;
  let finish = store.append_input(&guard, id, json!({"type": "user"})).await.unwrap();
  assert_eq!(store.event_read_caches.lock().unwrap().count_bytes_read, 0);
  guard.release().await.unwrap();
  store.append_chat_event(id, json!({"type": "user"})).await.unwrap();
  fsutil::atomic_write_text(&path, "{}\n").unwrap();
  assert_eq!(finish().unwrap()["event_index"].as_u64(), Some(2));
}
