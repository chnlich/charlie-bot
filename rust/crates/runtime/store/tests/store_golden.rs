use charliebot_store::test_doubles::{InertHooks, MovedBindings, extend_streamed};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use charliebot_core::config::{BackendsConfig, ConfigSchema};
use charliebot_core::fsutil::{atomic_write_text_renamed, is_sibling_name};
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::paths::PROBE_FILE_NAME;
use charliebot_core::proc_identity;
use charliebot_core::run_token;
use charliebot_services::RuntimeHooks;
use charliebot_store::aggregator::MessageAggregator;
use charliebot_store::layout::{fact_checkpoint_path, is_fact_checkpoint_file_name};
use charliebot_store::metadata::{
  SessionMetadata, SessionStatus, TASK_SCHEDULE_SLOTS, TaskApprover, TaskProfile, TaskSpec,
  TaskType, UtcDateTime, read_metadata_object,
};
use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
use charliebot_store::run_records::terminal_outcome;
use charliebot_store::session_fork::ReplacedSourceArchive;
use charliebot_store::{
  AccountLabelKeeper, AnchorFieldReconciler, ArchiveCursor, ControlGuard, CreateTask,
  EmptyRuntimeEventHooks, RetryRunFields, RunBlocker, RunDisplayState, RunKind, RunOrder,
  RunOutcome, RunOutcomeKind, RunPage, RunRecord, SequenceListingFields, StopResult, Store,
  StoreError, StoreHookFuture, StoreHooks, TaskCaller,
};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::completion::TaskCompletion;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, getpgid};
use regex::Regex;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";
const THREAD_ID: &str = "00000000-0000-4000-8000-000000000002";
const RUN_SESSION_ID: &str = "00000000-0000-4000-8000-000000000101";
const FIXED_TIME: &str = "2025-02-03T04:05:06.123456Z";
const RUN_OPS: &[&str] = &[
  "register",
  "retry",
  "retry_spec",
  "retry_manager_turn",
  "launch",
  "observation",
  "finish",
  "repeat_finish",
  "stop",
];
const RUN_RETRY_OPS: &[&str] = &["retry", "retry_spec", "retry_manager_turn"];
const RETRY_TASK_SPEC: &str = "synthetic retry task spec";
const GOLDEN_STORE_FIXTURE: &str = include_str!("fixtures/store_ops_golden.json");
const GOLDEN_MESSAGE_FIXTURE: &str = include_str!("fixtures/message_aggregator_golden.json");
const GOLDEN_PLAIN_TOOL_ROWS_FIXTURE: &str =
  include_str!("fixtures/aggregator_plain_tool_rows_golden.json");
const OPS: &[&str] = &[
  "persist_cc_session_id",
  "persist_native_backend",
  "persist_native_anchor_provenance",
  "clear_cc_session_anchor",
  "persist_account_label",
  "update_thinking_state",
  "mark_unread",
  "mark_read",
  "rename_session",
  "set_group",
  "rename_group",
  "delete_group",
  "archive_session",
  "unarchive_session",
  "delete_session_permanently",
  "update_slot_fields",
  "event_append",
];

#[tokio::test]
#[ignore = "integration"]
async fn store_operations_write_identical_files_and_read_each_others_output() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare", root.path(), &[]);
  let fixed = UtcDateTime::parse(FIXED_TIME).unwrap();

  for operation in OPS {
    let python_home = root.path().join(operation).join("python-home");
    let rust_home = root.path().join(operation).join("rust-home");
    let rust_store = make_store(&rust_home);
    let python_store = make_store(&python_home);
    let initial = rust_store.get_session(SESSION_ID).await.unwrap().unwrap();
    assert_eq!(initial.extra("left_by_deleted_package").unwrap()["text"], "你好");
    if *operation != "delete_session_permanently" {
      let python_metadata = python_store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
      assert_eq!(python_metadata.extra("left_by_deleted_package").unwrap()["values"][1], 2.5);
    }

    if *operation == "event_append" {
      let python_events = python_store.load_chat_events_sync(SESSION_ID).unwrap();
      assert_eq!(python_events.len(), 1);
      assert_eq!(python_events[0]["id"].as_str(), Some("synthetic-event-id"));
      rust_store.load_chat_events_sync(SESSION_ID).unwrap();
      rust_store
        .append_chat_event(
          SESSION_ID,
          json!({
            "type": "user",
            "id": "synthetic-event-id",
            "timestamp": "2025-02-03T04:05:06.123456+00:00",
            "content": "你好",
          }),
        )
        .await
        .unwrap();
    } else {
      match *operation {
        "persist_cc_session_id" => {
          assert_eq!(
            rust_store
              .persist_cc_session_id_at(SESSION_ID, "new-native-id", Some("new-backend"), fixed)
              .await
              .unwrap()
              .as_deref(),
            Some("new-native-id")
          );
        }
        "persist_native_backend" => {
          assert_eq!(
            rust_store.persist_native_backend(SESSION_ID, "new-backend").await.unwrap().as_deref(),
            Some("new-backend")
          );
        }
        "persist_native_anchor_provenance" => {
          rust_store
            .record_native_anchor_with_reset(
              SESSION_ID,
              "new-prompt-hash",
              "new-backend",
              Some("new-model"),
              false,
            )
            .await
            .unwrap();
        }
        "clear_cc_session_anchor" => rust_store.clear_cc_session_anchor(SESSION_ID).await.unwrap(),
        "persist_account_label" => {
          assert_eq!(
            rust_store.persist_account_label(SESSION_ID, "new-account").await.unwrap().as_deref(),
            Some("new-account")
          );
        }
        "update_thinking_state" => {
          rust_store.update_thinking_state(SESSION_ID, fixed).await.unwrap()
        }
        "mark_unread" => {
          assert!(rust_store.mark_unread(SESSION_ID).await.unwrap().unwrap().has_unread);
        }
        "mark_read" => {
          assert!(!rust_store.mark_read_seen(SESSION_ID, None).await.unwrap().unwrap().has_unread);
        }
        "rename_session" => {
          rust_store.rename_session_at(SESSION_ID, "renamed session", fixed).await.unwrap();
        }
        "set_group" => {
          rust_store.set_group_at(SESSION_ID, Some("new-group"), fixed).await.unwrap();
        }
        "rename_group" => {
          assert_eq!(
            rust_store.rewrite_group("old-group", Some("new-group"), Some(fixed)).await.unwrap(),
            1
          );
        }
        "delete_group" => {
          assert_eq!(rust_store.rewrite_group("old-group", None, Some(fixed)).await.unwrap(), 1);
        }
        "archive_session" => {
          rust_store.archive_session_at(SESSION_ID, fixed).await.unwrap();
        }
        "unarchive_session" => {
          rust_store.unarchive_session_at(SESSION_ID, fixed).await.unwrap();
        }
        "delete_session_permanently" => {
          assert!(rust_store.delete_session_permanently(SESSION_ID).await.unwrap());
        }
        "update_slot_fields" => {
          let mut values = Map::new();
          values.insert("slack_fixture_ts".to_string(), json!("new-slack-fixture"));
          rust_store.update_slot_fields(SESSION_ID, "slack", values).await.unwrap();
        }
        _ => unreachable!("the operation list names every operation"),
      }
    }

    if *operation == "delete_session_permanently" {
      assert!(!rust_store.session_dir(SESSION_ID).exists());
      assert!(!python_store.session_dir(SESSION_ID).exists());
    } else {
      let rust_metadata_path = rust_store.metadata_path(SESSION_ID);
      let python_metadata_path = python_store.metadata_path(SESSION_ID);
      assert_eq!(
        without_fields_the_reference_predates(&fs::read(&rust_metadata_path).unwrap()),
        fs::read(&python_metadata_path).unwrap(),
        "{operation}"
      );
    }
    if *operation != "delete_session_permanently" {
      assert!(
        rust_store
          .read_metadata_fresh(SESSION_ID)
          .unwrap()
          .unwrap()
          .extra("left_by_deleted_package")
          .is_some()
      );
      if *operation == "event_append" {
        assert_eq!(
          fs::read(rust_store.chat_events_path(SESSION_ID)).unwrap(),
          fs::read(python_store.chat_events_path(SESSION_ID)).unwrap()
        );
      }
      let thread_path = rust_store.thread_metadata_path(SESSION_ID, THREAD_ID);
      let thread = read_metadata_object(&thread_path).unwrap().unwrap();
      assert_eq!(thread["left_by_deleted_package"]["kept"], true);
    }
  }
  run_golden_helper("verify", root.path(), &[]);
}

#[tokio::test]
#[ignore = "integration"]
async fn keep_a_resource_class_key_from_an_older_session_file() {
  // A session file written before 637df0572 keeps its resource_class key as an unknown key, after the declared
  // fields. Rust reads it into the unknown keys and writes the same bytes back.
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_old_resource_class", root.path(), &[]);
  let python_bytes = fs::read(
    root.path().join("python-home").join("sessions").join(SESSION_ID).join("metadata.json"),
  )
  .unwrap();
  let rust_store = make_store(&root.path().join("rust-home"));
  fs::create_dir_all(rust_store.session_dir(SESSION_ID)).unwrap();
  fs::write(rust_store.metadata_path(SESSION_ID), &python_bytes).unwrap();

  let metadata = rust_store.read_metadata_fresh(SESSION_ID).unwrap().unwrap();
  assert_eq!(metadata.extra("resource_class"), Some(&json!("repair")));
  assert_eq!(
    without_fields_the_reference_predates(metadata.to_json_string(&slots(), true).as_bytes()),
    python_bytes.as_slice()
  );
}

#[tokio::test]
async fn archive_updates_global_indexes_and_control_appends_require_the_store_guard() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("archive-home");
  let store = make_store(&home);
  let metadata = SessionMetadata::new(SESSION_ID, "synthetic session", TaskProfile::Manager);
  let metadata_path = store.metadata_path(SESSION_ID);
  fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
  fs::write(&metadata_path, metadata.to_json_string(&slots(), true)).unwrap();
  let event_path = store.chat_events_path(SESSION_ID);
  fs::create_dir_all(event_path.parent().unwrap()).unwrap();
  fs::write(
    &event_path,
    "{\"type\": \"user\", \"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n{\"type\": \"user\", \"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
  ).unwrap();

  let archive = store
    .archive_events_before(SESSION_ID, UtcDateTime::parse("2025-02-03T00:00:00Z").unwrap())
    .await
    .unwrap()
    .unwrap();
  assert!(archive.ends_with("chat_events.2025-W06.jsonl"));
  assert_eq!(store.read_metadata_fresh(SESSION_ID).unwrap().unwrap().archive_offset, 1);
  let all = store.load_all_facts(SESSION_ID).unwrap();
  assert_eq!(
    all.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
    ["old", "new"]
  );
  let range: Vec<Value> = store
    .load_chat_events_range(SESSION_ID, 0, 1)
    .unwrap()
    .0
    .iter()
    .map(|event| event.to_value())
    .collect();
  assert_eq!(
    range,
    [json!({
      "type": "user", "id": "old", "timestamp": "2025-02-01T00:00:00Z"
    })]
  );
  assert_eq!(
    store.load_chat_events_range(SESSION_ID, 1, 2).unwrap().0[0]["id"].as_str(),
    Some("new")
  );
  assert_eq!(
    store.find_event_by_id(SESSION_ID, "old").unwrap().unwrap()["id"].as_str(),
    Some("old")
  );

  let guard = store.control_lock().await;
  let event =
    store.append_control_fact(&guard, SESSION_ID, json!({"type": "task_closed"})).await.unwrap();
  assert!(event["id"].is_string());
  let mut values = Map::new();
  values.insert("slack_fixture_ts".to_string(), json!("locked-update"));
  store.update_slot_fields_locked(&guard, SESSION_ID, "slack", values).await.unwrap();
  assert!(tokio::time::timeout(Duration::from_millis(10), store.control_lock()).await.is_err());
  let other_store = make_store(&root.path().join("other-home"));
  let foreign_guard = other_store.control_lock().await;
  assert!(
    store
      .append_control_fact(&foreign_guard, SESSION_ID, json!({"type": "task_closed"}))
      .await
      .is_err()
  );
  let mut foreign_values = Map::new();
  foreign_values.insert("slack_fixture_ts".to_string(), json!("foreign-update"));
  assert!(
    store
      .update_slot_fields_locked(&foreign_guard, SESSION_ID, "slack", foreign_values)
      .await
      .is_err()
  );
}

fn live_log_path(home: &Path) -> PathBuf {
  home.join("sessions").join(SESSION_ID).join("data").join("chat_events.jsonl")
}

fn archive_log_path(home: &Path) -> PathBuf {
  home
    .join("sessions")
    .join(SESSION_ID)
    .join("data")
    .join("archives")
    .join("chat_events.2025-W06.jsonl")
}

fn read_optional(path: &Path) -> Option<Vec<u8>> {
  match fs::read(path) {
    Ok(bytes) => Some(bytes),
    Err(error) if error.kind() == ErrorKind::NotFound => None,
    Err(error) => panic!("{}: {error}", path.display()),
  }
}

/// The archive rewrite's outcome for the two cases where the base reference differs by design. The rewrite keeps a blank
/// line in place and splits only on `\n`, so the events after it keep their indices (fix4 item 3). The base reference
/// dropped the blank line and split on a lone `\r`, which shifted those indices.
fn index_preserving_outcome(name: &str, live: &[u8]) -> Option<(usize, Vec<u8>, Option<Vec<u8>>)> {
  match name {
    // The blank line stays where it was, so the kept event keeps its index.
    "blank_line_of_x1c" => Some((
      1,
      b"\x1c\n{\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n".to_vec(),
      Some(b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n".to_vec()),
    )),
    // The `\r` sits inside a line that is not JSON, so nothing is archived and the log is not rewritten.
    "lone_cr_between_events" => Some((0, live.to_vec(), None)),
    _ => None,
  }
}

/// `Store::archive_events_before` runs on the same live-log bytes, one input per case. Each case must match in the
/// failure outcome, the archived count, and the live and archive bytes, except the cases `index_preserving_outcome`
/// names. A failed call must also leave the live log, the archive and `archive_offset` unchanged.
#[tokio::test]
#[ignore = "integration"]
async fn archive_events_before_matches_archive_old_chat_events_sync() {
  let cutoff = UtcDateTime::parse("2025-02-03T00:00:00Z").unwrap();
  let cases: [(&str, &[u8]); 9] = [
    (
      "invalid_utf8_in_kept_line",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\
        {\"id\": \"kept\xff\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
    ),
    (
      "crlf_lines",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\r\n\
        {\"id\": \"old-two\", \"timestamp\": \"2025-02-01T01:00:00Z\"}\r\n\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\r\n",
    ),
    (
      "lone_cr_between_events",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\r\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
    ),
    (
      "blank_line_of_x1c",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\x1c\n\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
    ),
    (
      "json_array_line",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n[1, 2]\n\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
    ),
    (
      "numeric_timestamp",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\
        {\"id\": \"numeric\", \"timestamp\": 1738368000}\n\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}\n",
    ),
    (
      "zero_timestamp",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\
        {\"id\": \"zero\", \"timestamp\": 0}\n\
        {\"id\": \"old-two\", \"timestamp\": \"2025-02-01T01:00:00Z\"}\n",
    ),
    (
      "empty_timestamp",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\
        {\"id\": \"empty\", \"timestamp\": \"\"}\n\
        {\"id\": \"old-two\", \"timestamp\": \"2025-02-01T01:00:00Z\"}\n",
    ),
    (
      "last_line_without_newline",
      b"{\"id\": \"old\", \"timestamp\": \"2025-02-01T00:00:00Z\"}\n\
        {\"id\": \"new\", \"timestamp\": \"2025-02-04T00:00:00Z\"}",
    ),
  ];
  let root = tempfile::tempdir().unwrap();
  for (name, live) in cases {
    let python_home = root.path().join(name).join("python-home");
    let rust_home = root.path().join(name).join("rust-home");
    for home in [&python_home, &rust_home] {
      let path = live_log_path(home);
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      fs::write(path, live).unwrap();
    }
    write_session_metadata(&rust_home, SESSION_ID, 0);
  }

  let names: Vec<&str> = cases.iter().map(|(name, _)| *name).collect();
  run_golden_helper("archive_cases", root.path(), &names);
  let python: Value =
    serde_json::from_str(&fs::read_to_string(root.path().join("archive-cases.json")).unwrap())
      .unwrap();

  for (name, live) in cases {
    let python_home = root.path().join(name).join("python-home");
    let rust_home = root.path().join(name).join("rust-home");
    let store = make_store(&rust_home);
    let metadata_before = fs::read(store.metadata_path(SESSION_ID)).unwrap();

    let result = store.archive_events_before(SESSION_ID, cutoff).await;
    let rust_failed = result.is_err();
    let rust_live = fs::read(live_log_path(&rust_home)).unwrap();
    let rust_archive = read_optional(&archive_log_path(&rust_home));
    let rust_count =
      rust_archive.as_ref().map_or(0, |bytes| bytes.iter().filter(|byte| **byte == b'\n').count());
    if let Some((archived, live_bytes, archive_bytes)) = index_preserving_outcome(name, live) {
      assert!(!rust_failed, "{name}: the index-preserving rewrite does not fail");
      assert_eq!(rust_count, archived, "{name}: archived count");
      assert_eq!(rust_live, live_bytes, "{name}: live log bytes");
      assert_eq!(rust_archive, archive_bytes, "{name}: archive bytes");
      continue;
    }

    let python_failed = python[name]["failed"].as_bool().unwrap();
    let python_count = python[name]["events_archived"].as_u64().unwrap() as usize;
    let python_live = fs::read(live_log_path(&python_home)).unwrap();
    let python_archive = read_optional(&archive_log_path(&python_home));

    println!(
      "{name}: python failed={python_failed} archived={python_count}; rust failed={rust_failed} archived={rust_count}"
    );
    assert_eq!(rust_failed, python_failed, "{name}: failure outcome");
    assert_eq!(rust_count, python_count, "{name}: archived count");
    assert_eq!(rust_live, python_live, "{name}: live log bytes");
    assert_eq!(rust_archive, python_archive, "{name}: archive bytes");
    if rust_failed {
      assert_eq!(rust_live, live, "{name}: a failed archive leaves the live log unchanged");
      assert!(rust_archive.is_none(), "{name}: a failed archive writes no archive file");
      assert_eq!(
        fs::read(store.metadata_path(SESSION_ID)).unwrap(),
        metadata_before,
        "{name}: archive_offset"
      );
    } else {
      assert_eq!(
        store.read_metadata_fresh(SESSION_ID).unwrap().unwrap().archive_offset,
        rust_count as i64
      );
    }
  }
}

#[test]
fn listing_filters_status_and_builds_stable_archived_pages() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  for (id, status, group, updated_at) in [
    ("session-a", SessionStatus::Archived, Some("Alpha"), "2025-02-01T00:00:00Z"),
    ("session-b", SessionStatus::Archived, None, "2025-02-02T00:00:00Z"),
    ("session-c", SessionStatus::Archived, Some("Beta"), "2025-02-03T00:00:00Z"),
    ("session-d", SessionStatus::Active, Some("Alpha"), "2025-02-04T00:00:00Z"),
  ] {
    let mut meta = SessionMetadata::new(id, id, TaskProfile::Manager);
    meta.status = status;
    meta.group = group.map(str::to_string);
    meta.updated_at = UtcDateTime::parse(updated_at).unwrap();
    let path = store.metadata_path(id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, meta.to_json_string(&slots(), true)).unwrap();
  }

  let listed = store.list_sessions(Some(SessionStatus::Archived), None, None).unwrap();
  assert_eq!(listed.rows.len(), 3);
  assert!(listed.rows.iter().all(|row| row.status == SessionStatus::Archived));
  assert_eq!(store.list_sessions(None, None, Some(true)).unwrap().rows.len(), 0);
  assert_eq!(store.list_sessions(None, None, Some(false)).unwrap().rows.len(), 4);
  assert_eq!(store.list_group_names().unwrap(), ["Alpha", "Beta"]);

  let first = store.list_archived_page(None, 2, None).unwrap();
  assert!(first.has_more);
  assert_eq!(
    first.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
    ["session-c", "session-b"]
  );
  assert_eq!(
    first.groups,
    [(Some("Alpha".to_string()), 1), (Some("Beta".to_string()), 1), (None, 1)]
  );
  let cursor = ArchiveCursor::parse(first.next_before.as_deref(), first.next_before_id.as_deref());
  let next = store.list_archived_page(None, 2, cursor.unwrap().as_ref()).unwrap();
  assert_eq!(next.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["session-a"]);
  assert!(!next.has_more);
  assert!(ArchiveCursor::parse(Some("2025-02-03T00:00:00Z"), None).is_err());
}

#[tokio::test]
#[ignore = "integration"]
async fn run_operations_share_record_and_fact_bytes() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_runs", root.path(), &[]);
  run_golden_helper("apply_runs", root.path(), &[]);
  let fixed = UtcDateTime::parse(FIXED_TIME).unwrap();

  let run_ops = RUN_OPS.iter().copied();
  for operation in run_ops {
    let is_retry = RUN_RETRY_OPS.contains(&operation);
    let operation_root = root.path().join(operation);
    let python_home = operation_root.join("python-result");
    let python_store = make_store(&python_home);
    let run_id = match operation {
      "register" => "run-register".to_string(),
      _ if is_retry => {
        charliebot_store::control_events::stable_run_id(RUN_SESSION_ID, "retry-request")
      }
      _ => "run-a".to_string(),
    };
    let python_run =
      python_store.read_run_sync(RUN_SESSION_ID, &run_id).unwrap().unwrap_or_else(|| {
        panic!(
          "recorded Python run {run_id} is absent at {}; files: {:?}",
          operation_root.display(),
          fs::read_dir(
            operation_root.join("python-result/sessions").join(RUN_SESSION_ID).join("data/runs")
          )
          .unwrap()
          .map(|entry| entry.unwrap().file_name())
          .collect::<Vec<_>>()
        )
      });
    assert_eq!(
      python_store.list_run_records_sync(RUN_SESSION_ID).unwrap().len(),
      if is_retry { 2 } else { 1 }
    );

    let shared_home = operation_root.join("shared-home");
    if shared_home.exists() {
      fs::remove_dir_all(&shared_home).unwrap();
    }
    copy_tree(&operation_root.join("seed-home"), &shared_home);
    let store = make_store(&shared_home);
    if matches!(operation, "finish" | "stop") {
      store.set_control_event_ids_for_replay(&["00000000-0000-4000-8000-000000000199"]);
    }

    match operation {
      "register" => {
        let guard = store.control_lock().await;
        let registered = store
          .register_run_locked(
            &guard,
            RUN_SESSION_ID,
            empty_run("run-register", RunKind::Work),
            Some("synthetic task spec"),
          )
          .await
          .unwrap();
        assert_eq!(registered.task_spec_hash, python_run.task_spec_hash);
        let duplicate = store
          .register_run_locked(
            &guard,
            RUN_SESSION_ID,
            empty_run("run-register", RunKind::Review),
            Some("ignored replacement"),
          )
          .await
          .unwrap();
        assert_eq!(duplicate.kind, RunKind::Work);
      }
      "retry" | "retry_spec" | "retry_manager_turn" => {
        let previous = store.read_run_sync(RUN_SESSION_ID, "run-previous").unwrap().unwrap();
        let task_spec = match operation {
          "retry" => None,
          _ => Some(RETRY_TASK_SPEC),
        };
        let input_event_ids = match operation {
          "retry_manager_turn" => previous.input_event_ids.clone(),
          _ => Vec::new(),
        };
        let fields = retry_fields(&previous, input_event_ids);
        let guard = store.control_lock().await;
        let retried = store
          .create_retry_run_locked(
            &guard,
            RUN_SESSION_ID,
            "retry-request",
            &previous.id,
            task_spec,
            fields.clone(),
          )
          .await
          .unwrap();
        assert_eq!(retried.id, run_id);
        assert_eq!(retried.retry_of_run_id.as_deref(), Some("run-previous"));
        assert_eq!(
          store
            .create_retry_run_locked(
              &guard,
              RUN_SESSION_ID,
              "retry-request",
              &previous.id,
              task_spec,
              fields
            )
            .await
            .unwrap(),
          retried
        );
      }
      "launch" => {
        store.record_launch(RUN_SESSION_ID, "run-a", 424242, "12345").await.unwrap();
      }
      "observation" => {
        let mut fields = Map::new();
        fields.insert("native_session_id".to_string(), json!("native-a"));
        fields.insert("model".to_string(), json!("model-b"));
        fields.insert("raw_log_ref".to_string(), json!("/tmp/run.raw"));
        store.record_observation(RUN_SESSION_ID, "run-a", fields).await.unwrap();
      }
      "finish" => {
        let guard = store.control_lock().await;
        let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
        outcome.input_event_ids = vec!["input-a".to_string()];
        outcome.exit_code = Some(0);
        outcome.ended_at = Some(fixed);
        store.record_finish_locked(guard, RUN_SESSION_ID, "run-a", outcome).await.unwrap();
      }
      "repeat_finish" => {
        let guard = store.control_lock().await;
        let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
        outcome.input_event_ids = vec!["ignored-input".to_string()];
        outcome.exit_code = Some(0);
        outcome.ended_at = Some(fixed);
        store.record_finish_locked(guard, RUN_SESSION_ID, "run-a", outcome).await.unwrap();
      }
      "stop" => {
        store.request_stop(RUN_SESSION_ID, "run-a", "stop-request").await.unwrap();
      }
      _ => unreachable!("the run operation list names every operation"),
    }

    assert_eq!(
      store.records_generation(),
      if is_retry
        || matches!(operation, "register" | "launch" | "observation" | "finish" | "repeat_finish")
      {
        1
      } else {
        0
      },
      "{operation}"
    );
    assert_run_files_equal(&python_home, &shared_home, &run_id, operation);
    let facts_path = store.chat_events_path(RUN_SESSION_ID);
    let python_facts_path = python_store.chat_events_path(RUN_SESSION_ID);
    assert_eq!(normalize_facts(&facts_path), normalize_facts(&python_facts_path), "{operation}");
    assert_eq!(store.read_run_sync(RUN_SESSION_ID, &run_id).unwrap().unwrap().id, run_id);
  }

  run_golden_helper_with_checkpoints(
    "verify_runs",
    root.path(),
    &[],
    &[
      "finish/shared-home/sessions/00000000-0000-4000-8000-000000000101",
      "repeat_finish/shared-home/sessions/00000000-0000-4000-8000-000000000101",
    ],
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn task_trees_share_nodes_gates_and_mutation_bytes() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_tasks", root.path(), &[]);

  let python_home = root.path().join("python-task-home");
  let rust_home = root.path().join("rust-task-home");
  copy_tree(&root.path().join("task-base"), &python_home);
  copy_tree(&root.path().join("task-base"), &rust_home);

  let python_seed = make_store_with_task_schedule_slots(&python_home);
  let rust_seed = Arc::new(make_store_with_task_schedule_slots(&rust_home));
  let rust_completion = make_completion(Arc::clone(&rust_seed), &rust_home);
  for store in [&python_seed, &*rust_seed] {
    let task_root = store.read_metadata_fresh("synthetic-task-root").unwrap().unwrap();
    assert_eq!(task_root.profile, TaskProfile::Manager);
    assert_eq!(store.child_ids(&task_root.id).unwrap().len(), 3);
    assert_eq!(store.task_state("synthetic-task-worker").unwrap(), "open");
    assert_eq!(
      store.last_ended_run_id("synthetic-task-worker").unwrap().as_deref(),
      Some("synthetic-failed-run")
    );
  }

  let reverse_home = root.path().join("rust-created-home");
  let reverse_store = make_store_with_task_schedule_slots(&reverse_home);
  for (session_id, request_id, parent) in [
    ("rust-created-root", "reverse-root-request", None),
    ("rust-created-child", "reverse-child-request", Some("rust-created-root")),
  ] {
    reverse_store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile: TaskProfile::Manager,
          task: None,
          name: Some(request_id.to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(session_id.to_string()),
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
  }
  run_golden_helper_with_checkpoints(
    "verify_rust_created",
    root.path(),
    &[],
    &[
      "python-task-home/sessions/synthetic-task-worker",
      "rust-created-home/sessions/rust-created-root",
      "rust-task-home/sessions/synthetic-task-worker",
    ],
  );

  run_golden_helper("mutate_tasks", root.path(), &["python-task-home"]);
  let child_request = CreateTask {
    request_id: "replayed-child-request".to_string(),
    task_parent_id: Some("synthetic-task-root".to_string()),
    profile: TaskProfile::Manager,
    task: None,
    name: Some("replayed child".to_string()),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let child =
    rust_seed.create_task(child_request.clone(), TaskCaller::System, Map::new()).await.unwrap();
  let child_event_count = rust_seed.load_chat_events_sync(&child.id).unwrap().len();
  let replay = rust_seed
    .create_task(
      CreateTask {
        request_id: child_request.request_id,
        task_parent_id: child_request.task_parent_id,
        profile: child_request.profile,
        task: child_request.task,
        name: Some("ignored replay name".to_string()),
        backend: child_request.backend,
        group: child_request.group,
        session_id: child_request.session_id,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(replay.id, child.id);
  assert_eq!(rust_seed.load_chat_events_sync(&child.id).unwrap().len(), child_event_count);
  let guard = rust_seed.control_lock().await;
  let mut slot_values = Map::new();
  slot_values.insert("slack_fixture_ts".to_string(), json!("updated-fixture"));
  rust_seed
    .update_task_slot_fields_locked(&guard, "synthetic-task-worker", "slack", slot_values)
    .await
    .unwrap();
  drop(guard);
  assert!(
    rust_completion
      .archive_unsuccessful_worker("synthetic-task-worker", "synthetic-failed-run", "failed")
      .await
      .unwrap()
  );
  assert!(
    !rust_completion
      .archive_unsuccessful_worker("synthetic-task-worker", "synthetic-failed-run", "failed")
      .await
      .unwrap()
  );
  let guard = rust_seed.control_lock().await;
  assert!(
    rust_seed
      .rebind_elone_bindings_locked(&guard, "synthetic-elone-source", "synthetic-elone-new")
      .await
      .unwrap()
  );
  drop(guard);

  run_golden_helper_with_checkpoints(
    "verify_tasks",
    root.path(),
    &["python-task-home"],
    &["rust-task-home/sessions/synthetic-task-root"],
  );
  run_golden_helper_with_checkpoints(
    "verify_tasks",
    root.path(),
    &["rust-task-home"],
    &["rust-task-home/sessions/synthetic-task-root"],
  );
  assert_eq!(
    normalized_files(&python_home),
    normalized_files_with_expected_checkpoints(&rust_home, &["sessions/synthetic-task-root"],)
  );
  rust_seed.invalidate_cache("synthetic-task-worker");
  rust_seed.invalidate_tree_index();
  assert_eq!(rust_seed.task_state("synthetic-task-worker").unwrap(), "archived");
  assert_eq!(
    rust_seed
      .read_metadata_fresh("synthetic-task-worker")
      .unwrap()
      .unwrap()
      .extra("slack_fixture_ts"),
    Some(&json!("updated-fixture"))
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn name_an_unnamed_node_from_a_corrupt_counter_the_same_way() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_counter", root.path(), &[]);

  let python_home = root.path().join("python-counter-home");
  let rust_home = root.path().join("rust-counter-home");
  copy_tree(&root.path().join("counter-base"), &python_home);
  copy_tree(&root.path().join("counter-base"), &rust_home);

  run_golden_helper("create_unnamed_node", root.path(), &["python-counter-home"]);
  let node = make_store(&rust_home)
    .create_task(
      CreateTask {
        request_id: "counter-request".to_string(),
        task_parent_id: Some("synthetic-counter-root".to_string()),
        profile: TaskProfile::Manager,
        task: None,
        name: None,
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(node.name, "Session 2");
  assert_eq!(
    normalized_files(&python_home),
    normalized_files_with_expected_checkpoints(&rust_home, &["sessions/synthetic-counter-root"],)
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn archive_a_subtree_into_the_same_fact_bytes() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_archive", root.path(), &[]);

  let python_home = root.path().join("python-archive-home");
  let rust_home = root.path().join("rust-archive-home");
  copy_tree(&root.path().join("archive-base"), &python_home);
  copy_tree(&root.path().join("archive-base"), &rust_home);

  run_golden_helper("archive_subtree", root.path(), &["python-archive-home"]);
  let rust_store = Arc::new(make_store(&rust_home));
  let rust_completion = make_completion(Arc::clone(&rust_store), &rust_home);
  let archived = rust_completion
    .archive_subtree(
      "synthetic-archive-root",
      Some("synthetic-archive-request"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  assert_eq!(
    archived,
    ["synthetic-archive-root", "synthetic-archive-mid", "synthetic-archive-leaf"]
  );
  let leaf_facts =
    fs::read_to_string(rust_home.join("sessions/synthetic-archive-leaf/data/chat_events.jsonl"))
      .unwrap();
  assert!(leaf_facts.contains("\"archived_with\": \"synthetic-archive-root\""));
  assert_eq!(
    normalized_files(&python_home),
    normalized_files_with_expected_checkpoints(
      &rust_home,
      // The archive makes the facts of each node it closes ready before its lock, which checkpoints them.
      &[
        "sessions/synthetic-archive-leaf",
        "sessions/synthetic-archive-mid",
        "sessions/synthetic-archive-root",
      ],
    )
  );
}

const FORK_ROOT_ID: &str = "synthetic-fork-root";

/// The fork and elone cases of the recorded store operations, in the same order.
const FORK_CASES: [(&str, &str, Option<i64>); 9] = [
  ("fork-null", "fork", None),
  ("fork-first", "fork", Some(0)),
  ("fork-middle", "fork", Some(2)),
  ("fork-last", "fork", Some(3)),
  ("fork-past-end", "fork", Some(4)),
  ("elone-first", "elone", Some(0)),
  ("elone-middle", "elone", Some(2)),
  ("elone-last", "elone", Some(3)),
  ("elone-past-end", "elone", Some(4)),
];

/// The elone redelivery step with no subtree close reports to redeliver: the fixture root has no children.
struct NoRedelivery;

impl ReplacedSourceArchive for NoRedelivery {
  fn archive_replaced_source_locked<'a>(
    &'a self,
    store: &'a Store,
    guard: &'a ControlGuard,
    source_id: &'a str,
    successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async move {
      if store.task_state(source_id)? != "open" {
        return Ok(());
      }
      let request_id = format!("elone-{}", Uuid::new_v4());
      let summary = format!("archived by elone successor {successor_id}");
      let event = charliebot_store::control_events::archived_close_event(
        source_id,
        &request_id,
        &summary,
        None,
        None,
        None,
        charliebot_store::control_events::ACTOR_USER,
        &[],
        &[],
      );
      store.append_control_fact(guard, source_id, event).await?;
      store.invalidate_tree_index();
      Ok(())
    })
  }
}

/// The session directory names under a home.
fn session_names(home: &Path) -> BTreeSet<String> {
  fs::read_dir(home.join("sessions"))
    .unwrap()
    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
    .collect()
}

/// The session directories created since the base home was copied.
fn fresh_sessions(home: &Path, base: &BTreeSet<String>) -> Vec<String> {
  session_names(home).difference(base).cloned().collect()
}

/// The home's normalized files, with each fresh session id replaced by one name: each implementation draws its own.
fn normalized_home(home: &Path, base: &BTreeSet<String>) -> BTreeMap<PathBuf, Vec<u8>> {
  normalized_home_with_expected_checkpoints(home, base, &[])
}

fn normalized_home_with_expected_checkpoints(
  home: &Path,
  base: &BTreeSet<String>,
  checkpoint_sessions: &[&str],
) -> BTreeMap<PathBuf, Vec<u8>> {
  let fresh = fresh_sessions(home, base);
  normalized_files_with_expected_checkpoints(home, checkpoint_sessions)
    .into_iter()
    .map(|(path, bytes)| {
      let mut path = path.to_string_lossy().into_owned();
      for id in &fresh {
        path = path.replace(id.as_str(), "generated-session");
      }
      (PathBuf::from(path), bytes)
    })
    .collect()
}

#[tokio::test]
#[ignore = "integration"]
async fn fork_and_elone_write_the_same_session_files_at_every_index() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_fork", root.path(), &[]);
  let base = root.path().join("fork-base");
  let base_sessions = session_names(&base);
  run_golden_helper("fork_cases", root.path(), &[]);
  let python_outcomes: BTreeMap<String, Value> =
    serde_json::from_str(&fs::read_to_string(root.path().join("fork-outcomes.json")).unwrap())
      .unwrap();

  for (name, operation, event_index) in FORK_CASES {
    let python_home = root.path().join(format!("python-{name}"));
    let rust_home = root.path().join(format!("rust-{name}"));
    copy_tree(&base, &rust_home);
    let store = make_store_with_task_schedule_slots(&rust_home);
    let rust = if operation == "fork" {
      store.fork_session(FORK_ROOT_ID, event_index, Some("synthetic")).await.map(|_| ())
    } else {
      let index = event_index.expect("an elone case names an index");
      store
        .elone_session(
          FORK_ROOT_ID,
          index,
          Some("synthetic"),
          &InertHooks,
          &InertHooks,
          &NoRedelivery,
        )
        .await
        .map(|_| ())
    };
    let rust_refused = match rust {
      Ok(()) => false,
      Err(StoreError::Invalid(_)) => true,
      Err(error) => panic!("{name}: unexpected store error {error:?}"),
    };
    assert_eq!(
      python_outcomes[name]["outcome"] == "refused",
      rust_refused,
      "{name}: refusal differs"
    );
    let created = usize::from(!rust_refused);
    assert_eq!(
      fresh_sessions(&python_home, &base_sessions).len(),
      created,
      "{name}: python session dirs"
    );
    assert_eq!(
      fresh_sessions(&rust_home, &base_sessions).len(),
      created,
      "{name}: rust session dirs"
    );
    let checkpoint_sessions = if operation == "elone" && !rust_refused {
      &["sessions/synthetic-fork-root"][..]
    } else {
      &[][..]
    };
    assert_eq!(
      normalized_home(&python_home, &base_sessions),
      normalized_home_with_expected_checkpoints(&rust_home, &base_sessions, checkpoint_sessions),
      "{name}"
    );
  }
}

/// A force-push grant is written only when set, a record from before the field loads with none, and a request with a
/// different grant has a different spec hash, which is what a replayed delegation compares.
#[test]
fn force_push_grant_is_written_only_when_set_and_changes_the_spec_hash() {
  let before: TaskSpec = serde_json::from_str(
    r#"{"goal":"ship","repo_path":null,"base_branch":null,"task_type":null,"keep_worktree":false,"cold_read":null}"#,
  )
  .unwrap();
  assert_eq!(before.force_push_branch, None);
  assert!(serde_json::to_value(&before).unwrap().get("force_push_branch").is_none());

  let granted =
    TaskSpec { force_push_branch: Some("sync/example-main".to_string()), ..before.clone() };
  let granted_json = serde_json::to_value(&granted).unwrap();
  assert_eq!(granted_json["force_push_branch"], "sync/example-main");
  assert_eq!(serde_json::from_value::<TaskSpec>(granted_json).unwrap(), granted);
  assert_ne!(
    charliebot_store::task_spec_hash(&before).unwrap(),
    charliebot_store::task_spec_hash(&granted).unwrap()
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn delegate_a_task_spec_into_the_same_node_run_and_spec_bytes() {
  let root = tempfile::tempdir().unwrap();
  run_golden_helper("prepare_delegate", root.path(), &[]);
  let base = root.path().join("delegate-base");

  // A run's task_spec_ref is an absolute path, so both implementations write under one home path, in turn.
  let shared_home = root.path().join("delegate-shared-home");
  copy_tree(&base, &shared_home);
  run_golden_helper("delegate_task", root.path(), &["delegate-shared-home"]);
  let python_home = root.path().join("delegate-python-result");
  copy_tree(&shared_home, &python_home);
  fs::remove_dir_all(&shared_home).unwrap();
  copy_tree(&base, &shared_home);

  let spec = TaskSpec {
    goal: "## Goal\n\nShip the synthetic change.\n\nKeep the public API.".to_string(),
    repo_path: Some("/home/synthetic/repo".to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let store = make_store(&shared_home);
  let child = store
    .create_task(
      CreateTask {
        request_id: "delegate-request".to_string(),
        task_parent_id: Some("synthetic-delegate-root".to_string()),
        profile: TaskProfile::Worker,
        task: Some(spec.clone()),
        name: None,
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Agent { session_id: "synthetic-delegate-root".to_string() },
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(child.name, "Ship the synthetic change.");
  let guard = store.control_lock().await;
  let record = RunRecord {
    charliebot_home: None,
    id: "synthetic-delegate-run".to_string(),
    session_id: child.id.clone(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: spec.repo_path.clone(),
    base_branch: spec.base_branch.clone(),
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  };
  store
    .register_run_locked(&guard, &child.id, record, Some(&serde_json::to_string(&spec).unwrap()))
    .await
    .unwrap();
  drop(guard);

  let run_dir =
    shared_home.join("sessions").join(&child.id).join("data/runs/synthetic-delegate-run");
  assert_eq!(
    fs::read_to_string(run_dir.join("task_spec.md")).unwrap(),
    serde_json::to_string(&spec).unwrap()
  );
  let created = store
    .load_chat_events_sync(&child.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"].as_str() == Some("task_created"))
    .unwrap();
  assert!(created["task_spec_hash"].is_string());
  let base_sessions = session_names(&base);
  let python_files = normalized_home(&python_home, &base_sessions);
  let rust_files = normalized_home_with_expected_checkpoints(
    &shared_home,
    &base_sessions,
    &["sessions/synthetic-delegate-root"],
  );
  if python_files != rust_files {
    for (path, python_bytes) in &python_files {
      if rust_files.get(path) != Some(python_bytes) {
        let rust_bytes = rust_files.get(path).map(Vec::as_slice).unwrap_or_default();
        let index = python_bytes
          .iter()
          .zip(rust_bytes)
          .position(|(python, rust)| python != rust)
          .unwrap_or(0);
        eprintln!(
          "first differing file {path:?}, offset {index}: python {:?}; rust {:?}",
          String::from_utf8_lossy(
            &python_bytes[index.saturating_sub(80)..(index + 160).min(python_bytes.len())]
          ),
          String::from_utf8_lossy(
            &rust_bytes[index.saturating_sub(80)..(index + 160).min(rust_bytes.len())]
          ),
        );
      }
    }
  }
  assert!(python_files == rust_files, "Python and Rust delegate files differ");
}

#[tokio::test]
#[ignore = "integration"]
async fn task_gate_matches_recorded_cases_and_the_parity_fixture_tree() {
  let root = tempfile::tempdir().unwrap();
  let cases = materialize_gate_cases();
  fs::write(
    root.path().join("gate-cases.json"),
    serde_json::to_vec(&json!({"cases": cases})).unwrap(),
  )
  .unwrap();
  run_golden_helper("gate_parity", root.path(), &[]);
  let expected: Value =
    serde_json::from_slice(&fs::read(root.path().join("gate-results.json")).unwrap()).unwrap();
  let store = make_store(&root.path().join("gate-cases-home"));
  for case in &cases {
    let name = case["name"].as_str().unwrap();
    let ids = &case["node_ids"];
    let (root_id, child_id, grandchild_id) = (
      ids["root"].as_str().unwrap().to_string(),
      ids["child"].as_str().unwrap().to_string(),
      ids["grandchild"].as_str().unwrap().to_string(),
    );
    let parents = &case["parents"];
    let profiles = &case["profiles"];
    let events = &case["events"];
    let states = &case["states"];
    let mut session_ids = HashMap::new();
    session_ids.insert("root", root_id);
    session_ids.insert("child", child_id);
    session_ids.insert("grandchild", grandchild_id);
    for node in ["root", "child", "grandchild"] {
      let session_id = session_ids[node].clone();
      let parent = parents[&session_id].as_str().map(str::to_string);
      let profile = match profiles[&session_id].as_str().unwrap() {
        "manager" => TaskProfile::Manager,
        "worker" => TaskProfile::Worker,
        profile => panic!("unknown gate profile {profile:?}"),
      };
      store
        .create_task(
          CreateTask {
            request_id: format!("{name}-{node}-request"),
            task_parent_id: parent,
            profile,
            task: (profile == TaskProfile::Worker)
              .then(|| TaskSpec { goal: format!("{name} {node}"), ..TaskSpec::default() }),
            name: Some(format!("{name} {node}")),
            backend: Some("synthetic".to_string()),
            group: None,
            session_id: Some(session_id.clone()),
          },
          TaskCaller::System,
          Map::new(),
        )
        .await
        .unwrap();
    }
    for node in ["root", "child", "grandchild"] {
      let session_id = session_ids[node].clone();
      for event in events[&session_id].as_array().unwrap() {
        store.append_chat_event(&session_id, event.clone()).await.unwrap();
      }
      if let Some(outcome) = states[&session_id].as_str() {
        let guard = store.control_lock().await;
        let close = charliebot_store::control_events::build_control_event(
          "task_closed",
          charliebot_store::control_events::ACTOR_SYSTEM,
          &session_id,
          None,
          None,
          [("outcome".to_string(), json!(outcome))],
        );
        store.append_control_fact(&guard, &session_id, close).await.unwrap();
      }
    }
    let start_id = case["start"].as_str().unwrap();
    let actual = match store.check_task_authorization(start_id) {
      Ok(()) => json!({"authorized": true, "reason": null}),
      Err(error) => json!({"authorized": false, "reason": error.to_string()}),
    };
    assert_eq!(actual, expected[name], "gate case {name}");
  }

  run_golden_helper("prepare_parity_gate", root.path(), &[]);
  let fixture_home = root.path().join("parity-fixture").join("home");
  let rust_fixture_home = root.path().join("parity-fixture-rust-home");
  copy_tree(&fixture_home.join("sessions"), &rust_fixture_home.join("sessions"));
  let fixture_store = make_store(&rust_fixture_home);
  let fixture_sessions: Vec<String> =
    fs::read_to_string(root.path().join("parity-fixture-sessions.txt"))
      .unwrap()
      .lines()
      .map(str::to_string)
      .collect();
  let fixture_expected: Value =
    serde_json::from_slice(&fs::read(root.path().join("parity-gate-results.json")).unwrap())
      .unwrap();
  assert!(!fixture_sessions.is_empty());
  for session_id in fixture_sessions {
    let actual = match fixture_store.check_task_authorization(&session_id) {
      Ok(()) => json!({"authorized": true, "reason": null}),
      Err(error) => json!({"authorized": false, "reason": error.to_string()}),
    };
    assert_eq!(actual, fixture_expected[&session_id], "parity fixture task {session_id}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn stop_checks_process_identity_and_reconciles_after_the_fact_is_durable() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());

  let mut mismatched = ordinary_sleep("30");
  let pid = mismatched.pid;
  let actual_start = mismatched.pid_start.clone();
  register_process_run(&store, "run-mismatch", pid, "forged-start").await;
  let stop_error =
    store.request_stop(RUN_SESSION_ID, "run-mismatch", "mismatch-stop").await.unwrap_err();
  let remained_alive = mismatched.try_wait().is_none();
  assert!(stop_error.to_string().contains("identity mismatch"));
  assert!(remained_alive);
  assert!(
    store
      .load_all_facts(RUN_SESSION_ID)
      .unwrap()
      .iter()
      .any(|event| event["type"].as_str() == Some("run_stop_requested")
        && event["run_id"].as_str() == Some("run-mismatch"))
  );
  assert_ne!(actual_start, "forged-start");

  let mut reconciled = isolated_sleep(root.path(), "30");
  let pid = reconciled.pid;
  let pid_start = reconciled.pid_start.clone();
  register_process_run(&store, "run-reconcile", pid, &pid_start).await;
  let event = charliebot_store::control_events::build_control_event(
    "run_stop_requested",
    charliebot_store::control_events::ACTOR_SYSTEM,
    RUN_SESSION_ID,
    Some("reconcile-stop-event"),
    Some(UtcDateTime::now()),
    [
      ("request_id".to_string(), json!("reconcile-stop")),
      ("run_id".to_string(), json!("run-reconcile")),
    ],
  );
  let guard = store.control_lock().await;
  store.append_control_fact(&guard, RUN_SESSION_ID, event).await.unwrap();
  drop(guard);

  let result = store.reconcile_stop_request(RUN_SESSION_ID, "run-reconcile").await.unwrap();
  let process_exited = reconciled.try_wait().is_some();
  assert!(process_exited);
  assert_eq!(result.outcome, Some(RunOutcomeKind::Interrupted));
  assert_eq!(
    store.run_display_state(RUN_SESSION_ID, "run-reconcile").unwrap(),
    RunDisplayState::Interrupted
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn stop_request_overrides_a_later_successful_finish() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, RUN_SESSION_ID, empty_run("run-stop-finish", RunKind::Work), None)
    .await
    .unwrap();
  drop(guard);

  store.request_stop(RUN_SESSION_ID, "run-stop-finish", "cancel:request").await.unwrap();
  let guard = store.control_lock().await;
  store
    .record_finish_locked(
      guard,
      RUN_SESSION_ID,
      "run-stop-finish",
      RunOutcome::new(RunOutcomeKind::Success),
    )
    .await
    .unwrap();

  let events = store.load_all_facts(RUN_SESSION_ID).unwrap();
  assert_eq!(
    terminal_outcome(&events, "run-stop-finish").unwrap(),
    Some(RunOutcomeKind::Interrupted)
  );
}

// A later finish fills only an empty ended_at, so the stopper's interrupted record without an exit code stays.
#[tokio::test]
async fn stopped_run_keeps_its_null_exit_code_after_a_late_process_finish() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, RUN_SESSION_ID, empty_run("run-late-exit", RunKind::Work), None)
    .await
    .unwrap();
  let stop_event = charliebot_store::control_events::build_control_event(
    "run_stop_requested",
    charliebot_store::control_events::ACTOR_SYSTEM,
    RUN_SESSION_ID,
    Some("run-late-exit-stop-event"),
    Some(UtcDateTime::now()),
    [
      ("request_id".to_string(), json!("cancel:late-exit")),
      ("run_id".to_string(), json!("run-late-exit")),
    ],
  );
  store.append_control_fact(&guard, RUN_SESSION_ID, stop_event).await.unwrap();
  store
    .record_finish_locked(
      guard,
      RUN_SESSION_ID,
      "run-late-exit",
      RunOutcome::new(RunOutcomeKind::Interrupted),
    )
    .await
    .unwrap();
  let mut process_finish = RunOutcome::new(RunOutcomeKind::Failed);
  process_finish.exit_code = Some(-15);
  let guard = store.control_lock().await;
  store.record_finish_locked(guard, RUN_SESSION_ID, "run-late-exit", process_finish).await.unwrap();

  let run = store.read_run_sync(RUN_SESSION_ID, "run-late-exit").unwrap().unwrap();
  let events = store.load_all_facts(RUN_SESSION_ID).unwrap();
  assert_eq!(run.exit_code, None);
  assert_eq!(
    terminal_outcome(&events, "run-late-exit").unwrap(),
    Some(RunOutcomeKind::Interrupted)
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn stop_escalates_to_sigkill_when_the_process_ignores_sigterm() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let mut process = isolated_shell(root.path(), "trap '' TERM; exec sleep 30");
  let pid = process.pid;
  let pid_start = process.pid_start.clone();
  let guard = store.control_lock().await;
  store
    .register_run_locked(
      &guard,
      RUN_SESSION_ID,
      launched_process_run("run-ignore-term", pid, &pid_start),
      None,
    )
    .await
    .unwrap();
  drop(guard);

  let result =
    store.request_stop(RUN_SESSION_ID, "run-ignore-term", "stop-escalate").await.unwrap();
  assert_eq!(result.outcome, Some(RunOutcomeKind::Interrupted));
  assert!(process.try_wait().is_some());
}

#[tokio::test]
#[ignore = "integration"]
async fn stop_refuses_a_process_that_is_not_its_own_group_leader() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let mut process = ordinary_sleep("30");
  let pid = process.pid;
  let pid_start = process.pid_start.clone();
  let process_group_id = process.process_group_id;
  assert_ne!(process_group_id, pid as i32);
  let guard = store.control_lock().await;
  store
    .register_run_locked(
      &guard,
      RUN_SESSION_ID,
      launched_process_run("run-wrong-group", pid, &pid_start),
      None,
    )
    .await
    .unwrap();
  drop(guard);

  let result = store.request_stop(RUN_SESSION_ID, "run-wrong-group", "stop-wrong-group").await;
  assert!(result.is_err(), "a process outside its own process group must not be signalled");
  assert!(process.try_wait().is_none());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_user_stop_leaves_a_process_of_another_home_running() {
  let root = tempfile::tempdir().unwrap();
  let other_home = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let mut process = isolated_sleep(other_home.path(), "30");
  let pid = process.pid;
  let pid_start = process.pid_start.clone();
  let guard = store.control_lock().await;
  store
    .register_run_locked(
      &guard,
      RUN_SESSION_ID,
      launched_process_run("run-other-home", pid, &pid_start),
      None,
    )
    .await
    .unwrap();
  drop(guard);

  let result =
    store.request_stop(RUN_SESSION_ID, "run-other-home", "stop-other-home").await.unwrap();
  assert_eq!(result.outcome, None);
  assert!(process.try_wait().is_none(), "a process of another home must stay running");
  let events = store.load_all_facts(RUN_SESSION_ID).unwrap();
  assert_eq!(terminal_outcome(&events, "run-other-home").unwrap(), None);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_user_stop_does_not_escalate_to_sigkill_on_a_process_of_another_home() {
  let root = tempfile::tempdir().unwrap();
  let other_home = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let mut process = isolated_shell(other_home.path(), "trap '' TERM; exec sleep 30");
  let pid = process.pid;
  let pid_start = process.pid_start.clone();
  let guard = store.control_lock().await;
  store
    .register_run_locked(
      &guard,
      RUN_SESSION_ID,
      launched_process_run("run-other-home-term", pid, &pid_start),
      None,
    )
    .await
    .unwrap();
  drop(guard);

  let result = store
    .request_stop(RUN_SESSION_ID, "run-other-home-term", "stop-other-home-term")
    .await
    .unwrap();
  assert_eq!(result.outcome, None);
  assert!(process.try_wait().is_none(), "a process of another home must stay running");
  let events = store.load_all_facts(RUN_SESSION_ID).unwrap();
  assert_eq!(terminal_outcome(&events, "run-other-home-term").unwrap(), None);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_user_stop_ends_a_run_whose_environment_names_its_home_through_a_symlink() {
  let root = tempfile::tempdir().unwrap();
  let links = tempfile::tempdir().unwrap();
  let link = links.path().join("home");
  std::os::unix::fs::symlink(root.path(), &link).unwrap();
  let store = make_store(root.path());
  let mut process = isolated_sleep(&link, "30");
  let pid = process.pid;
  let pid_start = process.pid_start.clone();
  let guard = store.control_lock().await;
  store
    .register_run_locked(
      &guard,
      RUN_SESSION_ID,
      launched_process_run("run-symlink-home", pid, &pid_start),
      None,
    )
    .await
    .unwrap();
  drop(guard);

  let result =
    store.request_stop(RUN_SESSION_ID, "run-symlink-home", "stop-symlink-home").await.unwrap();
  assert_eq!(result.outcome, Some(RunOutcomeKind::Interrupted));
  assert!(process.try_wait().is_some());
}

#[tokio::test]
#[ignore = "integration"]
async fn launch_refuses_a_durable_stop_and_preserves_the_first_start_time() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, RUN_SESSION_ID, empty_run("run-launch", RunKind::Work), None)
    .await
    .unwrap();
  drop(guard);

  let first =
    store.record_launch(RUN_SESSION_ID, "run-launch", 111111, "first-start").await.unwrap();
  let replacement =
    store.record_launch(RUN_SESSION_ID, "run-launch", 222222, "second-start").await.unwrap();
  assert_eq!(replacement.started_at, first.started_at);
  assert_eq!(
    (replacement.pid, replacement.pid_start.as_deref()),
    (Some(222222), Some("second-start"))
  );

  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, RUN_SESSION_ID, empty_run("run-queued-stop", RunKind::Work), None)
    .await
    .unwrap();
  drop(guard);
  store.request_stop(RUN_SESSION_ID, "run-queued-stop", "queued-stop").await.unwrap();
  let error = store
    .record_launch(RUN_SESSION_ID, "run-queued-stop", 333333, "third-start")
    .await
    .unwrap_err();
  assert!(matches!(error, StoreError::LaunchStopped(_)), "{error:?}");
  assert!(error.to_string().contains("has a stop request"));
  let queued = store.read_run_sync(RUN_SESSION_ID, "run-queued-stop").unwrap().unwrap();
  assert_eq!((queued.pid, queued.pid_start), (None, None));
  // The refusal records the stop: the run ends as interrupted, and a repeated launch is refused the same way.
  let facts = store.node_state(RUN_SESSION_ID).unwrap();
  assert_eq!(
    facts.runs.terminal_outcome("run-queued-stop").unwrap(),
    Some(RunOutcomeKind::Interrupted)
  );
  let repeated = store
    .record_launch(RUN_SESSION_ID, "run-queued-stop", 444444, "fourth-start")
    .await
    .unwrap_err();
  assert!(matches!(repeated, StoreError::LaunchStopped(_)), "{repeated:?}");
  let queued = store.read_run_sync(RUN_SESSION_ID, "run-queued-stop").unwrap().unwrap();
  assert_eq!((queued.pid, queued.pid_start), (None, None));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_late_stop_keeps_a_finished_runs_outcome_and_a_repeat_finish_keeps_its_exit_code() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, RUN_SESSION_ID, empty_run("run-done", RunKind::Work), None)
    .await
    .unwrap();
  store
    .record_finish_locked(
      guard,
      RUN_SESSION_ID,
      "run-done",
      RunOutcome::new(RunOutcomeKind::Success),
    )
    .await
    .unwrap();

  let stop = store.request_stop(RUN_SESSION_ID, "run-done", "late-stop").await.unwrap();
  assert_eq!(
    stop,
    StopResult {
      run_id: "run-done".to_string(),
      stop_requested: false,
      outcome: Some(RunOutcomeKind::Success)
    }
  );
  assert!(
    !store
      .load_all_facts(RUN_SESSION_ID)
      .unwrap()
      .iter()
      .any(|event| event["type"].as_str() == Some("run_stop_requested"))
  );

  let guard = store.control_lock().await;
  let mut repeat = RunOutcome::new(RunOutcomeKind::Failed);
  repeat.exit_code = Some(3);
  let repaired =
    store.record_finish_locked(guard, RUN_SESSION_ID, "run-done", repeat).await.unwrap();
  assert_eq!((repaired.exit_code, repaired.ended_at.is_some()), (None, true));
}

#[tokio::test]
async fn run_pages_walk_the_launch_order_and_refuse_a_malformed_cursor() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  let mut runs = vec![empty_run("queued-0", RunKind::Work), empty_run("queued-1", RunKind::Work)];
  runs.extend((0..5).map(|minute| launched_run(&format!("run-{minute}"), minute)));
  register_runs(&store, runs).await;

  let mut cursor: Option<String> = None;
  let mut pages = Vec::new();
  loop {
    let page =
      store.list_runs_page_sync(RUN_SESSION_ID, cursor.as_deref(), 2, RunOrder::Ascending).unwrap();
    pages.push(page.items.into_iter().map(|run| run.id).collect::<Vec<_>>());
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => break,
    }
  }
  let expected: Vec<Vec<&str>> = vec![
    vec!["queued-0", "queued-1"],
    vec!["run-0", "run-1"],
    vec!["run-2", "run-3"],
    vec!["run-4"],
  ];
  assert_eq!(pages, expected);
  assert!(
    store
      .list_runs_page_sync(RUN_SESSION_ID, Some("not-a-cursor"), 2, RunOrder::Ascending)
      .is_err()
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn last_ended_run_ranks_a_run_by_its_last_finish_fact() {
  let root = tempfile::tempdir().unwrap();
  let seed_home = root.path().join("last_ended").join("seed-home");
  let store = make_store(&seed_home);
  register_runs(&store, vec![launched_run("run-early", 1), launched_run("run-late", 2)]).await;
  finish_run(&store, "run-late", Some("2026-01-01T00:05:00Z")).await;
  // run-early has no ended_at mirror, so its last finish fact times it.
  append_finish_fact(&store, "run-early", "2026-01-01T00:03:00Z", "success").await;
  append_finish_fact(&store, "run-early", "2026-01-01T00:09:00Z", "failed").await;

  let (python, rust) = read_on_copies(root.path(), &seed_home, "last_ended", read_last_ended);
  assert_eq!(python, rust);
  assert_eq!(rust["last_ended_run_id"], "run-early");
}

#[tokio::test]
#[ignore = "integration"]
async fn terminal_outcome_is_the_last_finish_fact() {
  let root = tempfile::tempdir().unwrap();
  let seed_home = root.path().join("terminal_outcome").join("seed-home");
  let store = make_store(&seed_home);
  register_runs(&store, vec![launched_run("run-two-finishes", 1)]).await;
  finish_run(&store, "run-two-finishes", None).await;
  append_finish_fact(&store, "run-two-finishes", "2026-01-01T00:05:00Z", "failed").await;

  let (python, rust) =
    read_on_copies(root.path(), &seed_home, "terminal_outcome", read_terminal_outcome);
  assert_eq!(python, rust);
  assert_eq!(rust["terminal_outcome"], "failed");
}

#[tokio::test]
#[ignore = "integration"]
async fn descending_run_pages_and_cross_order_cursor_refusals_match_recorded() {
  let root = tempfile::tempdir().unwrap();
  let seed_home = root.path().join("pages").join("seed-home");
  let store = make_store(&seed_home);
  let mut runs = vec![empty_run("queued-0", RunKind::Work), empty_run("queued-1", RunKind::Work)];
  runs.extend((0..5).map(|minute| launched_run(&format!("run-{minute}"), minute)));
  register_runs(&store, runs).await;

  let (python, rust) = read_on_copies(root.path(), &seed_home, "pages", read_pages);
  assert_eq!(python, rust);
  assert_eq!(rust["descending"]["ids"], json!(["run-4", "run-3"]));
  assert_eq!(rust["descending_next"]["ids"], json!(["run-2", "run-1"]));
  assert!(
    rust["refused_ascending_cursor"].as_str().unwrap().contains("minted for ascending order")
  );
}

#[tokio::test]
async fn newest_run_is_the_latest_launch_and_a_queued_reservation_never_leads() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  assert_eq!(store.newest_run_record_sync(RUN_SESSION_ID).unwrap(), None);

  register_runs(&store, vec![launched_run("run-a", 1), launched_run("run-b", 1)]).await;
  assert_eq!(newest_run_id(&store), Some("run-b".to_string()), "equal launch times order by id");

  register_runs(&store, vec![empty_run("queued-0", RunKind::Work)]).await;
  assert_eq!(newest_run_id(&store), Some("run-b".to_string()));

  register_runs(&store, vec![launched_run("run-c", 2)]).await;
  assert_eq!(newest_run_id(&store), Some("run-c".to_string()));
}

#[tokio::test]
#[ignore = "integration"]
async fn run_blockers_name_each_run_that_blocks_a_structural_change() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  assert_eq!(store.run_blockers(RUN_SESSION_ID).unwrap(), Vec::new());

  register_runs(&store, vec![empty_run("run-queued", RunKind::Work)]).await;
  assert_eq!(
    store.run_blockers(RUN_SESSION_ID).unwrap(),
    vec![RunBlocker {
      run_id: "run-queued".to_string(),
      reason: "run run-queued is queued (pending dispatch)".to_string(),
    }]
  );
  // A durable stop settles a run that never launched, so it blocks nothing.
  store.request_stop(RUN_SESSION_ID, "run-queued", "stop-queued").await.unwrap();
  assert_eq!(store.run_blockers(RUN_SESSION_ID).unwrap(), Vec::new());

  let mut live = Command::new("sleep").arg("30").spawn().unwrap();
  let pid_start = proc_identity::read_pid_stat(live.id()).unwrap().pid_start;
  register_process_run(&store, "run-active", live.id(), &pid_start).await;
  let active = store.run_blockers(RUN_SESSION_ID).unwrap();
  finish_run(&store, "run-active", None).await;
  register_process_run(&store, "run-unresolved", live.id(), "forged-start").await;
  let unresolved = store.run_blockers(RUN_SESSION_ID).unwrap();
  live.kill().unwrap();
  live.wait().unwrap();
  assert_eq!(
    active,
    vec![RunBlocker {
      run_id: "run-active".to_string(),
      reason: "run run-active is active".to_string()
    }]
  );
  assert_eq!(
    unresolved,
    vec![RunBlocker {
      run_id: "run-unresolved".to_string(),
      reason: "run run-unresolved has an unresolved process identity (needs recovery)".to_string(),
    }]
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_session_with_two_blocked_runs_reports_both() {
  let root = tempfile::tempdir().unwrap();
  let seed_home = root.path().join("blockers").join("seed-home");
  let store = make_store(&seed_home);
  register_runs(
    &store,
    vec![
      launched_run("run-done", 1),
      empty_run("queued-a", RunKind::Work),
      empty_run("queued-stopped", RunKind::Work),
      unresolved_run("run-unresolved", 2),
    ],
  )
  .await;
  finish_run(&store, "run-done", None).await;
  store.request_stop(RUN_SESSION_ID, "queued-stopped", "stop-queued").await.unwrap();

  let (python, rust) = read_on_copies(root.path(), &seed_home, "blockers", read_blockers);
  assert_eq!(python, rust);
  assert_eq!(
    rust["blockers"],
    json!([
      "run queued-a is queued (pending dispatch)",
      "run run-unresolved has an unresolved process identity (needs recovery)",
    ])
  );
}

#[tokio::test]
async fn last_ended_run_follows_the_end_time_and_falls_back_to_the_finish_fact() {
  let root = tempfile::tempdir().unwrap();
  let store = make_store(root.path());
  register_runs(&store, vec![launched_run("run-early", 1), launched_run("run-late", 2)]).await;
  assert_eq!(store.last_ended_run_id(RUN_SESSION_ID).unwrap(), None);

  finish_run(&store, "run-late", Some("2026-01-01T00:03:00Z")).await;
  finish_run(&store, "run-early", Some("2026-01-01T00:05:00Z")).await;
  assert_eq!(store.last_ended_run_id(RUN_SESSION_ID).unwrap(), Some("run-early".to_string()));

  // A terminal run whose mirror lost its end time ranks by its finish fact, which is newer than both mirrors.
  clear_ended_at(&store, "run-late");
  assert_eq!(store.last_ended_run_id(RUN_SESSION_ID).unwrap(), Some("run-late".to_string()));
}

async fn register_runs(store: &Store, runs: Vec<RunRecord>) {
  let guard = store.control_lock().await;
  for run in runs {
    store.register_run_locked(&guard, RUN_SESSION_ID, run, None).await.unwrap();
  }
}

async fn finish_run(store: &Store, run_id: &str, ended_at: Option<&str>) {
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.ended_at = ended_at.map(|value| UtcDateTime::parse(value).unwrap());
  let guard = store.control_lock().await;
  store.record_finish_locked(guard, RUN_SESSION_ID, run_id, outcome).await.unwrap();
}

fn launched_run(id: &str, minute: u32) -> RunRecord {
  let mut run = empty_run(id, RunKind::Work);
  run.started_at = Some(UtcDateTime::parse(&format!("2026-01-01T00:{minute:02}:00Z")).unwrap());
  run
}

/// A launched run whose pid is above the kernel's PID_MAX_LIMIT (2^22), so no live process can hold it.
fn unresolved_run(id: &str, minute: u32) -> RunRecord {
  let mut run = launched_run(id, minute);
  run.pid = Some(2_147_483_646);
  run.pid_start = Some("forged-start".to_string());
  run
}

fn newest_run_id(store: &Store) -> Option<String> {
  store.newest_run_record_sync(RUN_SESSION_ID).unwrap().map(|run| run.id)
}

/// Append a run_finished fact directly, so one run can carry more than one.
async fn append_finish_fact(store: &Store, run_id: &str, timestamp: &str, outcome: &str) {
  let event = charliebot_store::control_events::build_control_event(
    "run_finished",
    charliebot_store::control_events::ACTOR_SYSTEM,
    RUN_SESSION_ID,
    None,
    Some(UtcDateTime::parse(timestamp).unwrap()),
    [
      ("run_id".to_string(), json!(run_id)),
      ("input_event_ids".to_string(), json!([])),
      ("outcome".to_string(), json!(outcome)),
    ],
  );
  let guard = store.control_lock().await;
  store.append_control_fact(&guard, RUN_SESSION_ID, event).await.unwrap();
}

fn clear_ended_at(store: &Store, run_id: &str) {
  let path = store.run_metadata_path(RUN_SESSION_ID, run_id);
  let mut record: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  record["ended_at"] = Value::Null;
  fs::write(&path, record.to_string()).unwrap();
}

fn retry_fields(previous: &RunRecord, input_event_ids: Vec<String>) -> RetryRunFields {
  RetryRunFields {
    kind: previous.kind,
    backend: previous.backend.clone(),
    model: previous.model.clone(),
    repo_path: previous.repo_path.clone(),
    base_branch: previous.base_branch.clone(),
    branch_name: previous.branch_name.clone(),
    worktree_path: previous.worktree_path.clone(),
    work_commits: previous.work_commits,
    review_start_sha: previous.review_start_sha.clone(),
    sequence_ref: previous.sequence_ref.clone(),
    review_of_run_id: previous.review_of_run_id.clone(),
    input_event_ids,
  }
}

async fn register_process_run(store: &Store, run_id: &str, pid: u32, pid_start: &str) {
  let mut run = empty_run(run_id, RunKind::Work);
  run.pid = Some(pid);
  run.pid_start = Some(pid_start.to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, RUN_SESSION_ID, run, None).await.unwrap();
}

struct GuardedProcess {
  child: Child,
  pid: u32,
  pid_start: String,
  process_group_id: i32,
}

impl GuardedProcess {
  /// A process of its own group that names `home` as its CharlieBot home, so the store under `home` may stop it.
  fn isolated(home: &Path, command: &str, args: &[&str]) -> Self {
    let mut command = Command::new(command);
    command.args(args).env(CHARLIEBOT_HOME_ENV, home).process_group(0);
    Self::spawn(command)
  }

  fn ordinary(command: &str, args: &[&str]) -> Self {
    let mut command = Command::new(command);
    command.args(args);
    Self::spawn(command)
  }

  fn spawn(mut command: Command) -> Self {
    let child = command.spawn().unwrap();
    let pid = child.id();
    let pid_start = proc_identity::read_pid_stat(pid).unwrap().pid_start;
    let process_group_id = getpgid(Some(Pid::from_raw(pid as i32))).unwrap().as_raw();
    GuardedProcess { child, pid, pid_start, process_group_id }
  }

  fn try_wait(&mut self) -> Option<ExitStatus> {
    self.child.try_wait().unwrap()
  }
}

impl Drop for GuardedProcess {
  fn drop(&mut self) {
    let identity_matches =
      proc_identity::read_pid_stat(self.pid).is_some_and(|stat| stat.pid_start == self.pid_start);
    if identity_matches && self.process_group_id == self.pid as i32 {
      let _ = killpg(Pid::from_raw(self.process_group_id), Signal::SIGKILL);
    } else if identity_matches {
      let _ = self.child.kill();
    }
    let _ = self.child.wait();
  }
}

fn isolated_sleep(home: &Path, seconds: &str) -> GuardedProcess {
  GuardedProcess::isolated(home, "sleep", &[seconds])
}

fn isolated_shell(home: &Path, script: &str) -> GuardedProcess {
  GuardedProcess::isolated(home, "sh", &["-c", script])
}

fn ordinary_sleep(seconds: &str) -> GuardedProcess {
  GuardedProcess::ordinary("sleep", &[seconds])
}

fn launched_process_run(run_id: &str, pid: u32, pid_start: &str) -> RunRecord {
  let mut run = empty_run(run_id, RunKind::Work);
  run.pid = Some(pid);
  run.pid_start = Some(pid_start.to_string());
  run.started_at = Some(UtcDateTime::now());
  run
}

/// Build the completion owner over one test store, with the dispatch backend its close facts deliver through.
fn make_completion(store: Arc<Store>, home: &Path) -> Arc<TaskCompletion> {
  let features =
    charliebot_services::test_home::features_over_store(home, store, Arc::new(RuntimeHooks::new()));
  TaskCompletion::with_dispatcher(features).0
}

fn make_store(home: &Path) -> Store {
  make_store_with_slots(home, slots())
}

fn make_store_with_task_schedule_slots(home: &Path) -> Store {
  let mut slots = slots();
  let cron = slots
    .iter_mut()
    .find(|slot| slot.owner == "cron")
    .expect("the test store registers the cron slot");
  cron.fields = vec![
    SlotField { name: "scheduled_task", default: Value::Null },
    SlotField { name: TASK_SCHEDULE_SLOTS, default: Value::Null },
  ];
  make_store_with_slots(home, slots)
}

fn make_store_with_slots(home: &Path, slots: Vec<MetadataSlot>) -> Store {
  fs::create_dir_all(home).unwrap();
  let cfg = charliebot_core::config::load_config(home, &ConfigSchema::default()).unwrap();
  let account_labels: Arc<dyn AccountLabelKeeper> = Arc::new(TestAccountLabelKeeper);
  let anchor_reconciler: Arc<dyn AnchorFieldReconciler> =
    Arc::new(TestAnchorReconciler { account_labels: Arc::clone(&account_labels) });
  let sequence_listing: Arc<dyn SequenceListingFields> = Arc::new(InertHooks);
  Store::new(
    cfg,
    slots,
    StoreHooks {
      account_labels: Some(account_labels),
      anchor_reconciler: Some(anchor_reconciler),
      sequence_listing: Some(sequence_listing),
      runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
      sequence_archive: Some(Arc::new(InertHooks)),
      sequence_binding_mover: Some(Arc::new(MovedBindings)),
    },
  )
  .unwrap()
}

fn slots() -> Vec<MetadataSlot> {
  vec![
    MetadataSlot {
      owner: "backend_pool",
      on: MetadataFile::Session,
      after: None,
      fields: vec![
        SlotField { name: "backend_from_pool", default: json!(false) },
        SlotField { name: "route", default: Value::Null },
      ],
    },
    MetadataSlot {
      owner: "cron",
      on: MetadataFile::Session,
      after: Some("backend"),
      fields: vec![
        SlotField { name: "scheduled_task", default: Value::Null },
        SlotField { name: "last_scheduled_run", default: Value::Null },
        SlotField { name: "last_run_status", default: Value::Null },
        SlotField { name: "last_scheduled_cron", default: Value::Null },
      ],
    },
    MetadataSlot {
      owner: "slack",
      on: MetadataFile::Session,
      after: Some("successor_session_id"),
      fields: vec![
        SlotField { name: "slack_origin", default: Value::Null },
        SlotField { name: "slack_fixture_ts", default: Value::Null },
      ],
    },
    MetadataSlot {
      owner: "discord",
      on: MetadataFile::Session,
      after: Some("successor_session_id"),
      fields: vec![
        SlotField { name: "discord_origin", default: Value::Null },
        SlotField { name: "discord_fixture_id", default: Value::Null },
      ],
    },
    MetadataSlot {
      owner: "web_reply",
      on: MetadataFile::Session,
      after: None,
      fields: vec![SlotField { name: "web_status", default: Value::Null }],
    },
    MetadataSlot {
      owner: "claude_code",
      on: MetadataFile::Session,
      after: Some("cc_session_started_at"),
      fields: vec![SlotField { name: "claude_account", default: Value::Null }],
    },
    MetadataSlot {
      owner: "claude_code",
      on: MetadataFile::Thread,
      after: Some("exit_code"),
      fields: vec![SlotField { name: "claude_session_id", default: Value::Null }],
    },
  ]
}

struct TestAccountLabelKeeper;

impl AccountLabelKeeper for TestAccountLabelKeeper {
  fn record_account_label(
    &self,
    meta: &mut SessionMetadata,
    label: Option<&str>,
  ) -> Result<bool, StoreError> {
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

struct TestAnchorReconciler {
  account_labels: Arc<dyn AccountLabelKeeper>,
}

impl AnchorFieldReconciler for TestAnchorReconciler {
  fn reconcile(
    &self,
    disk: &SessionMetadata,
    attempted: &mut SessionMetadata,
  ) -> Result<(), StoreError> {
    attempted.cc_session_id.clone_from(&disk.cc_session_id);
    attempted.native_backend.clone_from(&disk.native_backend);
    let label = self.account_labels.account_label(disk);
    if self.account_labels.account_label(attempted) != label {
      self.account_labels.record_account_label(attempted, label.as_deref())?;
    }
    Ok(())
  }
}

fn run_golden_helper(mode: &str, root: &Path, extra: &[&str]) {
  run_golden_helper_with_checkpoints(mode, root, extra, &[]);
}

fn run_golden_helper_with_checkpoints(
  mode: &str,
  root: &Path,
  extra: &[&str],
  checkpoint_sessions: &[&str],
) {
  let mut args = vec![mode];
  args.extend_from_slice(extra);
  let _ = run_golden_helper_args_with_checkpoints(root, &args, checkpoint_sessions);
}

fn run_golden_message_aggregator(events: &Value) -> Value {
  let fixture: Value = serde_json::from_str(GOLDEN_MESSAGE_FIXTURE).unwrap();
  assert_eq!(fixture["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
  assert_eq!(&fixture["request"], events);
  fixture["expected"].clone()
}

fn run_golden_helper_args(root: &Path, args: &[&str]) -> String {
  run_golden_helper_args_with_checkpoints(root, args, &[])
}

fn run_golden_helper_args_with_checkpoints(
  root: &Path,
  args: &[&str],
  checkpoint_sessions: &[&str],
) -> String {
  let fixture: Value = serde_json::from_str(GOLDEN_STORE_FIXTURE).unwrap();
  assert_eq!(fixture["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
  let calls = fixture["calls"].as_array().unwrap();
  let matching = calls
    .iter()
    .filter(|call| {
      call["mode"] == args[0]
        && call["extra_args"]
          .as_array()
          .unwrap()
          .iter()
          .map(Value::as_str)
          .collect::<Option<Vec<_>>>()
          .unwrap()
          == args[1..]
    })
    .collect::<Vec<_>>();
  assert_eq!(matching.len(), 1, "one recorded output for {} {args:?}", args[0]);
  let call = matching[0];
  let expected_files = call["files"].as_array().unwrap();
  let stdout = materialize_fixture_text(call["stdout"].as_str().unwrap(), root);
  if args[0].starts_with("verify") {
    assert_recorded_tree(root, expected_files, checkpoint_sessions);
  } else if args[0] != "read_runs" {
    fs::remove_dir_all(root).unwrap();
    fs::create_dir_all(root).unwrap();
    for file in expected_files {
      let path = root.join(materialize_fixture_text(file["path"].as_str().unwrap(), root));
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      let bytes = if let Some(hex) = file["content"]["hex"].as_str() {
        decode_hex(hex)
      } else {
        materialize_fixture_text(file["content"].as_str().unwrap(), root).into_bytes()
      };
      fs::write(&path, bytes).unwrap();
      assert!(path.is_file(), "recorded helper output file {} was not written", path.display());
    }
  }
  stdout
}

fn materialize_fixture_text(text: &str, root: &Path) -> String {
  let now = "2026-10-27T14:00:00Z";
  let mut value = text
    .replace("$TMPROOT", &root.to_string_lossy())
    .replace("$SYNTHETIC_ROOT/repo", "/home/synthetic/repo")
    .replace("$SYNTHETIC_ROOT", &root.join("synthetic-root").to_string_lossy())
    .replace(
      "$REPO",
      &PathBuf::from(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).unwrap().to_string_lossy(),
    )
    .replace("$HOME", &root.join("home").to_string_lossy())
    .replace("$TIME_LOG", "2026-10-27 14:00:00")
    .replace("$RUN_LOG", "/tmp/run.raw")
    .replace("$PID", "424242");
  static TIME_TOKEN: OnceLock<Regex> = OnceLock::new();
  static ID_TOKEN: OnceLock<Regex> = OnceLock::new();
  let times = TIME_TOKEN.get_or_init(|| Regex::new(r"\$TIME_\d+").unwrap());
  value = times.replace_all(&value, now).to_string();
  let ids = ID_TOKEN.get_or_init(|| Regex::new(r"\$ID_(\d+)").unwrap());
  ids
    .replace_all(&value, |captures: &regex::Captures<'_>| {
      let index = captures[1].parse::<u64>().unwrap() + 500_000;
      format!("00000000-0000-4000-8000-{index:012}")
    })
    .to_string()
}

fn decode_hex(value: &str) -> Vec<u8> {
  value
    .as_bytes()
    .as_chunks::<2>()
    .0
    .iter()
    .map(|digits| {
      let text = std::str::from_utf8(digits).unwrap();
      u8::from_str_radix(text, 16).unwrap()
    })
    .collect()
}

fn assert_recorded_tree(root: &Path, expected_files: &[Value], checkpoint_sessions: &[&str]) {
  fn normalize_content(text: &str) -> Vec<u8> {
    let uuid = Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let timestamp =
      Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})").unwrap();
    let mut ids = HashMap::<String, String>::new();
    let normalized = uuid.replace_all(text, |captures: &regex::Captures<'_>| {
      let value = captures.get(0).unwrap().as_str();
      let next = ids.len();
      ids.entry(value.to_string()).or_insert_with(|| format!("generated-id-{next}")).clone()
    });
    timestamp.replace_all(&normalized, "<wall-clock>").as_bytes().to_vec()
  }
  fn normalize_path(path: &str) -> String {
    Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
      .unwrap()
      .replace_all(path, "<uuid>")
      .to_string()
  }

  let actual_files = check_checkpoints(normalize_tree(root, true), checkpoint_sessions);
  let mut actual = actual_files
    .into_iter()
    .map(|(path, content)| (normalize_path(path.to_str().unwrap()), content))
    .collect::<Vec<_>>();
  let mut expected = expected_files
    .iter()
    .map(|file| {
      let path = materialize_fixture_text(file["path"].as_str().unwrap(), root);
      let content = if let Some(hex) = file["content"]["hex"].as_str() {
        decode_hex(hex)
      } else {
        normalize_content(&materialize_fixture_text(file["content"].as_str().unwrap(), root))
      };
      (normalize_path(&path), content)
    })
    .collect::<Vec<_>>();
  actual.sort();
  expected.sort();
  if actual != expected {
    let mismatch = actual.iter().zip(&expected).position(|(actual, expected)| actual != expected);
    let index = mismatch.unwrap_or_else(|| actual.len().min(expected.len()));
    let actual_entry =
      actual.get(index).map(|(path, bytes)| (path, String::from_utf8_lossy(bytes)));
    let expected_entry =
      expected.get(index).map(|(path, bytes)| (path, String::from_utf8_lossy(bytes)));
    panic!(
      "Rust store tree differs from the recorded Python helper output: files {}/{}, first mismatch at {index}; actual={actual_entry:?}, expected={expected_entry:?}",
      actual.len(),
      expected.len(),
    );
  }
}

/// Copy one seeded home to a reference copy and a Rust copy, then read each copy through its own implementation.
fn read_on_copies(
  root: &Path,
  seed_home: &Path,
  case: &str,
  rust_read: fn(&Store) -> Value,
) -> (Value, Value) {
  let case_root = root.join(case);
  copy_tree(seed_home, &case_root.join("python-home"));
  copy_tree(seed_home, &case_root.join("rust-home"));
  let python = serde_json::from_str(&run_golden_helper_args(root, &["read_runs", case])).unwrap();
  (python, rust_read(&make_store(&case_root.join("rust-home"))))
}

fn read_pages(store: &Store) -> Value {
  let ascending = store.list_runs_page_sync(RUN_SESSION_ID, None, 2, RunOrder::Ascending).unwrap();
  let descending =
    store.list_runs_page_sync(RUN_SESSION_ID, None, 2, RunOrder::Descending).unwrap();
  let descending_next = store
    .list_runs_page_sync(RUN_SESSION_ID, descending.next_cursor.as_deref(), 2, RunOrder::Descending)
    .unwrap();
  let empty_started_at_cursor = raw_run_cursor(&json!({ "s": "", "i": "queued-0" }));
  let empty_started_at = store
    .list_runs_page_sync(RUN_SESSION_ID, Some(&empty_started_at_cursor), 2, RunOrder::Ascending)
    .unwrap();
  let truthy_order_cursor =
    raw_run_cursor(&json!({ "s": "2026-01-01T00:04:00+00:00", "i": "run-4", "d": "false" }));
  let truthy_order_flag = store
    .list_runs_page_sync(RUN_SESSION_ID, Some(&truthy_order_cursor), 2, RunOrder::Descending)
    .unwrap();
  json!({
    "ascending": page_json(&ascending),
    "descending": page_json(&descending),
    "descending_next": page_json(&descending_next),
    "empty_started_at": page_json(&empty_started_at),
    "truthy_order_flag": page_json(&truthy_order_flag),
    "refused_ascending_cursor": refusal(store.list_runs_page_sync(
      RUN_SESSION_ID,
      ascending.next_cursor.as_deref(),
      2,
      RunOrder::Descending,
    )),
    "refused_descending_cursor": refusal(store.list_runs_page_sync(
      RUN_SESSION_ID,
      descending.next_cursor.as_deref(),
      2,
      RunOrder::Ascending,
    )),
  })
}

fn raw_run_cursor(payload: &Value) -> String {
  run_token::b64url_encode(serde_json::to_string(payload).unwrap().as_bytes())
}

fn page_json(page: &RunPage) -> Value {
  json!({ "ids": page.items.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(), "next_cursor": page.next_cursor })
}

fn refusal<T>(result: Result<T, StoreError>) -> String {
  result.err().expect("the cursor is refused under the other order").to_string()
}

fn read_last_ended(store: &Store) -> Value {
  json!({ "last_ended_run_id": store.last_ended_run_id(RUN_SESSION_ID).unwrap() })
}

fn read_terminal_outcome(store: &Store) -> Value {
  let events = store.load_all_facts(RUN_SESSION_ID).unwrap();
  json!({ "terminal_outcome": terminal_outcome(&events, "run-two-finishes").unwrap() })
}

fn read_blockers(store: &Store) -> Value {
  let reasons = store
    .run_blockers(RUN_SESSION_ID)
    .unwrap()
    .into_iter()
    .map(|blocker| blocker.reason)
    .collect::<Vec<_>>();
  json!({ "blockers": reasons })
}

/// The home's files for a parity comparison. Each text file is compared without the fields the recorded Python reference
/// predates (`without_fields_the_reference_predates`).
fn normalized_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
  normalize_tree(root, false)
}

fn normalize_tree(root: &Path, keep_viewed: bool) -> BTreeMap<PathBuf, Vec<u8>> {
  fn normalize(text: &str) -> Vec<u8> {
    static UUID: OnceLock<Regex> = OnceLock::new();
    static TIMESTAMP: OnceLock<Regex> = OnceLock::new();
    let uuid = UUID.get_or_init(|| {
      Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap()
    });
    let timestamp = TIMESTAMP.get_or_init(|| {
      Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})").unwrap()
    });
    let mut ids = HashMap::<String, String>::new();
    let with_ids = uuid.replace_all(text, |captures: &regex::Captures<'_>| {
      let value = captures.get(0).unwrap().as_str();
      let next = ids.len();
      ids.entry(value.to_string()).or_insert_with(|| format!("generated-id-{next}")).clone()
    });
    timestamp.replace_all(&with_ids, "<wall-clock>").as_bytes().to_vec()
  }

  fn collect(
    root: &Path,
    directory: &Path,
    keep_viewed: bool,
    output: &mut BTreeMap<PathBuf, Vec<u8>>,
  ) {
    for entry in fs::read_dir(directory).unwrap() {
      let entry = entry.unwrap();
      let path = entry.path();
      if entry.file_type().unwrap().is_dir() {
        collect(root, &path, keep_viewed, output);
      } else if !is_sibling_name(&entry.file_name()) {
        let bytes = fs::read(&path).unwrap();
        let normalized = match std::str::from_utf8(&bytes) {
          Ok(text) => filter_reference_fields(&normalize(text), keep_viewed),
          Err(_) => bytes,
        };
        output.insert(path.strip_prefix(root).unwrap().to_path_buf(), normalized);
      }
    }
  }

  let mut output = BTreeMap::new();
  collect(root, root, keep_viewed, &mut output);
  output
}

/// Compare every file except the fact checkpoint of each session directory in `checkpoint_sessions` and the
/// run conclusions it keeps. `checkpoint_sessions` names the directories this Rust read is expected to write
/// a checkpoint for. The recorded Python reference predates conclusion.md, so the test checks each one by its
/// run directory instead of against the recording.
fn normalized_files_with_expected_checkpoints(
  root: &Path,
  checkpoint_sessions: &[&str],
) -> BTreeMap<PathBuf, Vec<u8>> {
  check_checkpoints(normalized_files(root), checkpoint_sessions)
}

fn check_checkpoints(
  mut files: BTreeMap<PathBuf, Vec<u8>>,
  checkpoint_sessions: &[&str],
) -> BTreeMap<PathBuf, Vec<u8>> {
  let expected = checkpoint_sessions
    .iter()
    .map(|&session| fact_checkpoint_path(Path::new(session)))
    .collect::<BTreeSet<_>>();
  let actual = files
    .keys()
    .filter(|path| {
      path.file_name().and_then(|name| name.to_str()).is_some_and(is_fact_checkpoint_file_name)
    })
    .cloned()
    .collect::<BTreeSet<_>>();
  assert_eq!(actual, expected, "Rust wrote the expected fact checkpoint paths");
  for path in expected {
    let bytes = files.remove(&path).expect("the expected fact checkpoint is present");
    let header_end =
      bytes.iter().position(|byte| *byte == b'\n').expect("the checkpoint has a header line");
    let header: Value =
      serde_json::from_slice(&bytes[..header_end]).expect("the checkpoint header is JSON");
    assert!(header["archived"].as_u64().is_some(), "the checkpoint records its archived prefix");
    assert!(header["covered"].as_u64().is_some(), "the checkpoint records its covered live prefix");
    assert!(header["offset"].as_u64().is_some(), "the checkpoint records its live-log offset");
  }
  let conclusions = files
    .keys()
    .filter(|path| path.file_name().and_then(|name| name.to_str()) == Some(CONCLUSION_FILE_NAME))
    .cloned()
    .collect::<Vec<_>>();
  for path in conclusions {
    let run_parent = path.parent().and_then(Path::parent).and_then(Path::file_name);
    assert_eq!(
      run_parent.and_then(|name| name.to_str()),
      Some("runs"),
      "the conclusion sits in a run directory"
    );
    files.remove(&path);
  }
  files
}

fn gate_node_ids(name: &str) -> (String, String, String) {
  (format!("gate-{name}-root"), format!("gate-{name}-child"), format!("gate-{name}-grandchild"))
}

fn materialize_gate_cases() -> Vec<Value> {
  gate_cases()
    .into_iter()
    .map(|mut case| {
      let name = case["name"].as_str().unwrap();
      let (root, child, grandchild) = gate_node_ids(name);
      let ids = HashMap::from([("root", root), ("child", child), ("grandchild", grandchild)]);
      for key in ["parents", "profiles", "states", "events"] {
        let source = case[key].as_object().unwrap().clone();
        let mut mapped = Map::new();
        for (node, value) in source {
          let node_id = &ids[node.as_str()];
          let value = if key == "parents" {
            value.as_str().map_or(Value::Null, |parent| Value::String(ids[parent].clone()))
          } else {
            value.clone()
          };
          mapped.insert(node_id.clone(), value);
        }
        case[key] = Value::Object(mapped);
      }
      let start = case["start"].as_str().unwrap();
      case["start"] = Value::String(ids[start].clone());
      case["node_ids"] =
        json!({"root": ids["root"], "child": ids["child"], "grandchild": ids["grandchild"]});
      case
    })
    .collect()
}

fn gate_cases() -> Vec<Value> {
  let manager_profiles = json!({"root": "manager", "child": "manager", "grandchild": "manager"});
  let empty_states = json!({});
  let mut cases = Vec::new();
  let mut add = |name: &str, start: &str, events: Value, states: Value, profiles: Value| {
    cases.push(json!({
      "name": name,
      "start": start,
      "parents": {"root": null, "child": "root", "grandchild": "child"},
      "profiles": profiles,
      "states": states,
      "events": events,
    }));
  };
  add(
    "user-at-root",
    "root",
    json!({"root": [{"id": "root-user", "type": "user", "content": "Inspect the flaky test."}], "child": [], "grandchild": []}),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "user-at-child",
    "child",
    json!({"root": [], "child": [{"id": "child-user", "type": "user", "content": "Which file holds it?"}], "grandchild": []}),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "grandchild-inherits-root",
    "grandchild",
    json!({
      "root": [{"id": "root-user", "type": "user", "content": "Check the test."}],
      "child": [{"type": "agent_message", "content": "progress"}],
      "grandchild": [{"type": "agent_message", "content": "progress"}]
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "nearest-user-on-chain",
    "grandchild",
    json!({
      "root": [{"id": "root-user", "type": "user", "content": "Check the test."}],
      "child": [{"id": "child-user", "type": "user", "content": "Which file holds it?"}],
      "grandchild": [{"type": "agent_message", "content": "progress"}]
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  for state in ["completed", "cancelled", "archived"] {
    add(
      &format!("closed-root-{state}"),
      "grandchild",
      json!({
        "root": [{"id": "root-user", "type": "user", "content": "Ship it?"}],
        "child": [],
        "grandchild": [{"id": "child-user", "type": "user", "content": "Go ahead."}]
      }),
      json!({"root": state}),
      manager_profiles.clone(),
    );
    add(
      &format!("closed-start-{state}"),
      "grandchild",
      json!({
        "root": [{"id": "root-user", "type": "user", "content": "Ship it?"}],
        "child": [],
        "grandchild": [{"id": "child-user", "type": "user", "content": "Go ahead."}]
      }),
      json!({"grandchild": state}),
      manager_profiles.clone(),
    );
  }
  let machine = json!([
    {"type": "agent_message", "content": "take off"},
    {"type": "scheduled_trigger", "content": "take off"},
    {"type": "child_report", "content": "take off"},
    {"type": "user", "content": [{"type": "tool_result", "content": "take off"}]}
  ]);
  // A recorded thread summon on the root is a user request for the chain below it.
  let slack_summon = json!({
    "type": "agent_message",
    "content": "Slack 线程召唤",
    "slack": {"channel_id": "C123", "thread_ts": "1700000000.000100", "mention_ts": "1700000000.000200"}
  });
  let legacy_slack_summon = json!({
    "type": "agent_message",
    "content": "Slack 线程召唤：帮我看下这个 flaky 的测试",
    "slack": {"channel_id": "C123", "thread_ts": "1700000000.000100", "mention_ts": "1700000000.000200"}
  });
  let discord_summon = json!({
    "type": "agent_message",
    "content": "Discord thread summon",
    "discord": {"guild_id": "G123", "channel_id": "C123", "thread_id": "T123", "mention_id": "M123"}
  });
  for (name, summon) in [
    ("summon-slack-at-root", slack_summon.clone()),
    ("summon-legacy-slack-at-root", legacy_slack_summon),
    ("summon-discord-at-root", discord_summon),
  ] {
    add(
      name,
      "grandchild",
      json!({"root": [summon], "child": [], "grandchild": []}),
      empty_states.clone(),
      manager_profiles.clone(),
    );
  }
  // A thread nudge, a plain agent message, a web-reply nudge, a scheduled trigger and a child report each leave the
  // chain without a user request.
  let refusals = [
    (
      "slack-nudge-only",
      json!({
        "type": "agent_message",
        "content": "Slack 线程召唤 nudge",
        "slack": {"channel_id": "C123", "thread_ts": "1700000000.000100", "nudge_of": "1700000000.000200"}
      }),
    ),
    ("plain-agent-message-only", json!({"type": "agent_message", "content": "take off"})),
    (
      "web-reply-nudge-only",
      json!({"type": "agent_message", "content": "web reply nudge", "web_reply": {"nudge_of": "1700000000.000200"}}),
    ),
    ("scheduled-trigger-only", json!({"type": "scheduled_trigger", "content": "take off"})),
    ("child-report-only", json!({"type": "child_report", "content": "take off"})),
  ];
  for (name, event) in refusals {
    add(
      name,
      "grandchild",
      json!({"root": [event], "child": [], "grandchild": []}),
      empty_states.clone(),
      manager_profiles.clone(),
    );
  }
  // A summon before the node's newest clone_start belongs to the source. One after it counts.
  add(
    "summon-before-clone-marker",
    "child",
    json!({
      "root": [{"type": "agent_message", "content": "take off"}],
      "child": [slack_summon.clone(), {"type": "clone_start", "content": ""}],
      "grandchild": []
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "summon-after-clone-marker",
    "child",
    json!({
      "root": [{"type": "agent_message", "content": "take off"}],
      "child": [{"type": "clone_start", "content": ""}, slack_summon],
      "grandchild": []
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "machine-input-only",
    "grandchild",
    json!({"root": machine.clone(), "child": machine.clone(), "grandchild": machine}),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "clone-marker-clears-copied-user",
    "child",
    json!({
      "root": [],
      "child": [
        {"id": "source-user", "type": "user", "content": "the source request"},
        {"type": "clone_start"}
      ],
      "grandchild": []
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "clone-marker-keeps-own-user",
    "child",
    json!({
      "root": [],
      "child": [
        {"type": "clone_start"},
        {"id": "own-user", "type": "user", "content": "the child's own request"}
      ],
      "grandchild": []
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "later-clone-marker-clears-own-user",
    "child",
    json!({
      "root": [],
      "child": [
        {"type": "clone_start"},
        {"id": "own-user", "type": "user", "content": "the child's own request"},
        {"type": "clone_start"}
      ],
      "grandchild": []
    }),
    empty_states.clone(),
    manager_profiles.clone(),
  );
  add(
    "worker-start-is-refused",
    "grandchild",
    json!({"root": [{"type": "user", "content": "An unrelated root request."}], "child": [], "grandchild": []}),
    empty_states,
    json!({"root": "manager", "child": "manager", "grandchild": "worker"}),
  );
  drop(add);
  cases
}

fn empty_run(id: &str, kind: RunKind) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: id.to_string(),
    session_id: RUN_SESSION_ID.to_string(),
    kind,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: None,
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  }
}

fn copy_tree(source: &Path, destination: &Path) {
  fs::create_dir_all(destination).unwrap();
  for entry in fs::read_dir(source).unwrap() {
    let entry = entry.unwrap();
    let target = destination.join(entry.file_name());
    if entry.file_type().unwrap().is_dir() {
      copy_tree(&entry.path(), &target);
    } else {
      fs::copy(entry.path(), target).unwrap();
    }
  }
}

fn assert_run_files_equal(python_home: &Path, rust_home: &Path, run_id: &str, operation: &str) {
  let relative = Path::new("sessions").join(RUN_SESSION_ID).join("data").join("runs").join(run_id);
  let python_dir = python_home.join(&relative);
  let rust_dir = rust_home.join(relative);
  let python_metadata = normalize_model(&python_dir.join("metadata.json"));
  assert!(
    !python_metadata.contains("\"claimed_at\""),
    "the recorded Python run predates claimed_at: {operation}"
  );
  assert!(
    !python_metadata.contains("\"charliebot_home\""),
    "the recorded Python run predates charliebot_home: {operation}"
  );
  let rust_metadata = normalize_model(&rust_dir.join("metadata.json"));
  assert_eq!(
    python_metadata.as_bytes(),
    without_fields_the_reference_predates(rust_metadata.as_bytes()),
    "{operation}"
  );
  let python_spec = python_dir.join("task_spec.md");
  let rust_spec = rust_dir.join("task_spec.md");
  assert_eq!(python_spec.exists(), rust_spec.exists(), "{operation}");
  if python_spec.exists() {
    assert_eq!(fs::read(python_spec).unwrap(), fs::read(rust_spec).unwrap(), "{operation}");
  }
}

/// `text` without the fields that the recorded Python output predates: each `claimed_at` line, which the store writes
/// only when a claim or a registration with input ids sets it, the `charliebot_home` property of a run record, and the
/// session metadata's `last_seen_seq` and `last_viewed_at`, which postdate the recording. The home property is the
/// record's last field, so its removal also drops the comma that joins it to the field before it. Every other line is
/// compared as written.
fn without_fields_the_reference_predates(text: &[u8]) -> Vec<u8> {
  filter_reference_fields(text, false)
}

fn filter_reference_fields(text: &[u8], keep_viewed: bool) -> Vec<u8> {
  let without_predated: Vec<u8> = text
    .split_inclusive(|byte| *byte == b'\n')
    .filter(|line| {
      let line = line.trim_ascii_start();
      !line.starts_with(b"\"claimed_at\":")
        && !line.starts_with(b"\"last_seen_seq\":")
        && (keep_viewed || !line.starts_with(b"\"last_viewed_at\":"))
    })
    .flatten()
    .copied()
    .collect();
  let stored_home =
    regex::bytes::Regex::new(r#",\n[ \t]*"charliebot_home": "[^"\n]*"(\n[ \t]*\})"#).unwrap();
  stored_home
    .replace_all(&without_predated, |captures: &regex::bytes::Captures<'_>| captures[1].to_vec())
    .into_owned()
}

fn normalize_model(path: &Path) -> String {
  let mut raw = fs::read_to_string(path).unwrap();
  let value: Value = serde_json::from_str(&raw).unwrap();
  for key in ["started_at", "ended_at"] {
    if let Some(Value::String(timestamp)) = value.get(key) {
      let field = format!("\"{key}\": {}", serde_json::to_string(timestamp).unwrap());
      assert_eq!(raw.matches(&field).count(), 1, "{key} in {}", path.display());
      raw = raw.replace(&field, &format!("\"{key}\": \"<wall-clock>\""));
    }
  }
  raw
}

fn normalize_facts(path: &Path) -> Vec<String> {
  let raw = match fs::read_to_string(path) {
    Ok(raw) => raw,
    Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
    Err(error) => panic!("{}: {error}", path.display()),
  };
  raw
    .lines()
    .map(|line| {
      let value: Value = serde_json::from_str(line).unwrap();
      let mut normalized = line.to_string();
      if let Some(Value::String(timestamp)) = value.get("timestamp") {
        let field = format!("\"timestamp\": {}", serde_json::to_string(timestamp).unwrap());
        assert_eq!(normalized.matches(&field).count(), 1, "{line}");
        normalized = normalized.replace(&field, "\"timestamp\": \"<wall-clock>\"");
      }
      normalized
    })
    .collect()
}

fn write_session_metadata(home: &Path, session_id: &str, archive_offset: i64) {
  let mut meta = SessionMetadata::new(session_id, "seed", TaskProfile::Manager);
  meta.archive_offset = archive_offset;
  let path = home.join("sessions").join(session_id).join("metadata.json");
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, meta.to_json_string(&slots(), true)).unwrap();
}

/// Run one read-parity case: the Rust test builds one fixture home and copies it for the reference and Rust.
/// It asks the reference helper for its answer, and compares the store's results against it.
fn parity_case_dir(root: &Path, case: &str) -> PathBuf {
  let case_dir = root.join(case);
  fs::create_dir_all(&case_dir).unwrap();
  case_dir
}

#[tokio::test]
#[ignore = "integration"]
async fn range_read_matches_when_archive_offset_is_positive_and_lines_are_blank_or_malformed() {
  let root = tempfile::tempdir().unwrap();
  let case_dir = parity_case_dir(root.path(), "range_read");
  let base = case_dir.join("base-home");
  let session_dir = base.join("sessions").join(SESSION_ID);
  let archive_dir = session_dir.join("data").join("archives");
  fs::create_dir_all(&archive_dir).unwrap();
  let mut archive_body = String::new();
  for index in 0..6 {
    archive_body.push_str(&format!(
      "{{\"id\": \"old-{index}\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}}\n"
    ));
  }
  fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), archive_body).unwrap();
  fs::write(
    session_dir.join("data").join("chat_events.jsonl"),
    b"{\"id\": \"a0\"}\n\n{bad json\n{\"id\": \"a1\"}\r\n{\"id\": \"a2\"}\n{\"id\": \"a3\"}",
  )
  .unwrap();
  write_session_metadata(&base, SESSION_ID, 6);

  copy_tree(&base, &case_dir.join("python-home"));
  copy_tree(&base, &case_dir.join("rust-home"));
  run_golden_helper("parity:range_read", &case_dir, &[SESSION_ID]);
  let expected: Vec<Value> =
    serde_json::from_str(&fs::read_to_string(case_dir.join("expected.json")).unwrap()).unwrap();

  let store = make_store(&case_dir.join("rust-home"));
  for window in &expected {
    let (events, has_more) = store
      .load_chat_events_range(
        SESSION_ID,
        window["start"].as_u64().unwrap() as usize,
        window["end"].as_u64().unwrap() as usize,
      )
      .unwrap();
    assert_eq!(has_more, window["has_more"].as_bool().unwrap(), "window {window}");
    let event_values = Value::Array(events.iter().map(|event| event.to_value()).collect());
    assert_eq!(event_values, window["events"], "window {window}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn listing_and_raw_scan_skip_a_malformed_metadata_file() {
  let root = tempfile::tempdir().unwrap();
  let case_dir = parity_case_dir(root.path(), "listing_raw_scan");
  let base = case_dir.join("base-home");
  for (id, status, updated_at) in
    [("good-a", "active", "2025-02-01T00:00:00Z"), ("good-b", "archived", "2025-02-02T00:00:00Z")]
  {
    let mut meta = SessionMetadata::new(id, id, TaskProfile::Manager);
    meta.status =
      if status == "archived" { SessionStatus::Archived } else { SessionStatus::Active };
    meta.updated_at = UtcDateTime::parse(updated_at).unwrap();
    let path = base.join("sessions").join(id).join("metadata.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, meta.to_json_string(&slots(), true)).unwrap();
  }
  let corrupt = base.join("sessions").join("corrupt").join("metadata.json");
  fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
  fs::write(&corrupt, "{corrupt").unwrap();
  let empty = base.join("sessions").join("empty").join("metadata.json");
  fs::create_dir_all(empty.parent().unwrap()).unwrap();
  fs::write(&empty, "   ").unwrap();

  copy_tree(&base, &case_dir.join("python-home"));
  copy_tree(&base, &case_dir.join("rust-home"));
  run_golden_helper("parity:listing_raw_scan", &case_dir, &[SESSION_ID]);
  let expected: Value =
    serde_json::from_str(&fs::read_to_string(case_dir.join("expected.json")).unwrap()).unwrap();

  let store = make_store(&case_dir.join("rust-home"));
  let mut listed_ids: Vec<String> =
    store.load_session_metas(None).unwrap().into_iter().map(|meta| meta.id).collect();
  listed_ids.sort();
  let mut python_ids: Vec<&str> =
    expected["listed"].as_object().unwrap().keys().map(String::as_str).collect();
  python_ids.sort();
  assert_eq!(listed_ids.iter().map(String::as_str).collect::<Vec<_>>(), python_ids);
  for meta in store.load_session_metas(None).unwrap() {
    assert_eq!(expected["listed"][meta.id.as_str()]["name"], meta.name.as_str());
    assert_eq!(
      expected["listed"][meta.id.as_str()]["status"],
      serde_json::to_value(meta.status).unwrap()
    );
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn load_all_facts_matches_fact_history_over_a_stale_archive_file() {
  let root = tempfile::tempdir().unwrap();
  let case_dir = parity_case_dir(root.path(), "facts");
  let base = case_dir.join("base-home");
  let session_dir = base.join("sessions").join(SESSION_ID);
  let archive_dir = session_dir.join("data").join("archives");
  fs::create_dir_all(&archive_dir).unwrap();
  // One stale row beyond the archive offset: the offset says 2 archived rows, the archive file
  // holds 4, and the count composition reads only through the offset.
  let mut archive_body = String::new();
  for index in 0..4 {
    archive_body.push_str(&format!("{{\"id\": \"archived-{index}\"}}\n"));
  }
  fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), archive_body).unwrap();
  fs::write(
    session_dir.join("data").join("chat_events.jsonl"),
    b"{\"id\": \"live-0\"}\n{\"id\": \"live-1\"}\n{\"id\": \"live-2\"}\n",
  )
  .unwrap();
  write_session_metadata(&base, SESSION_ID, 2);

  copy_tree(&base, &case_dir.join("python-home"));
  copy_tree(&base, &case_dir.join("rust-home"));
  run_golden_helper("parity:facts", &case_dir, &[SESSION_ID]);
  let expected: Vec<Value> =
    serde_json::from_str(&fs::read_to_string(case_dir.join("expected.json")).unwrap()).unwrap();

  let store = make_store(&case_dir.join("rust-home"));
  let facts = store.load_all_facts(SESSION_ID).unwrap();
  assert_eq!(
    Value::Array(facts.iter().map(|event| event.to_value()).collect()),
    Value::Array(expected)
  );
}

/// Every content and metadata shape that the aggregator iterates must feed the Rust code too.
///
/// A native transcript event carries `message.content` as a plain string rather than a list of
/// blocks. The characters are iterated and ignored, and the Rust code likewise reads the string
/// as no blocks. The other fields here follow the same empty-list and truthiness rules.
#[test]
fn message_aggregator_accepts_every_recorded_shape() {
  let events = json!([
    {"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "draft"}]}},
    {
      "type": "user",
      "message": {"role": "user", "content": "synthetic native prompt"},
      "parentUuid": null,
      "sessionId": "synthetic-session",
      "uuid": "synthetic-native-event",
      "timestamp": "2026-01-01T00:00:00Z",
    },
    {"type": "user", "message": {"role": "user", "content": {"nested": true}}},
    {"type": "assistant", "message": {"role": "assistant", "content": "plain string content"}},
    {"type": "assistant", "message": {"role": "assistant", "content": {"nested": "object"}}},
    {"type": "assistant", "message": {"role": "assistant", "content": [
      {"type": "tool_use", "name": "ExitPlanMode", "input": {"plan": {"steps": ["one"]}}}
    ]}},
    {"type": "model_fallback_notice", "served_models": "abc", "configured_model": "synthetic-model"},
    {"type": "task_input_acknowledged", "input_ids": "xy", "note": "synthetic note"},
    {
      "type": "run_header",
      "kind": "work",
      "launched": 1,
      "launch_failed": 0,
      "tool_calls": "2",
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {
      "type": "run_header",
      "kind": "work",
      "launched": true,
      "launch_failed": false,
      "tool_calls": "1_000",
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {
      "type": "run_header",
      "kind": "work",
      "launched": true,
      "launch_failed": false,
      "tool_calls": -0.75,
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {
      "type": "run_header",
      "kind": "work",
      "launched": true,
      "launch_failed": false,
      "tool_calls": "9223372036854775808",
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {
      "type": "run_header",
      "kind": "work",
      "launched": true,
      "launch_failed": false,
      "tool_calls": 2.75,
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {
      "type": "run_header",
      "kind": "work",
      "launched": true,
      "launch_failed": false,
      "tool_calls": true,
      "task_spec_ref": "synthetic-spec",
      "launch_prompt_ref": "synthetic-prompt",
      "state": "done",
    },
    {"type": "context_compacted", "trigger": "auto", "compact_metadata": {"pre_tokens": true, "post_tokens": 1000}},
  ]);
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let mut rust_frames = Vec::new();
  for event in events.as_array().unwrap() {
    rust_frames.extend(aggregator.feed(event).unwrap());
  }
  assert_recorded_drafts(rust_frames, run_golden_message_aggregator(&events));
}

/// Compare a live frame feed with a recording whose stream frames are whole-draft snapshots. The live feed
/// sends only the new text, so its appends are accumulated and each frame's draft is compared with that
/// frame's recorded snapshot. Every other frame must match exactly.
fn assert_recorded_drafts(actual: Vec<Value>, recorded: Value) {
  let recorded = without_repeated_snapshots(recorded.as_array().unwrap());
  let mut actual = actual.into_iter();
  let (mut content, mut thinking, mut tools) = (String::new(), String::new(), Value::Null);
  let indexed_frames = recorded.iter().enumerate();
  for (index, frame) in indexed_frames {
    let live = actual.next().unwrap_or_else(|| panic!("the feed ended before frame {index}"));
    if frame["type"] != "stream" {
      assert_eq!(live, *frame, "frame {index} differs from the recording");
      content.clear();
      thinking.clear();
      tools = Value::Null;
      continue;
    }
    assert_eq!(live["type"], "stream", "frame {index} is not a stream frame: {live:?}");
    if let Some(append) = live["append"].as_str() {
      content = extend_streamed(&content, append, live["length"].as_u64());
    }
    if let Some(append) = live["thinking_append"].as_str() {
      thinking = extend_streamed(&thinking, append, live["thinking_length"].as_u64());
    }
    if let Some(frame_tools) = live.get("tools") {
      // A live frame carries the rows from `tools_from` on. The page keeps the rows before it.
      tools = match live["tools_from"].as_u64() {
        Some(from) => {
          let mut held = tools.as_array().cloned().unwrap_or_default();
          held.truncate(from as usize);
          held.extend(frame_tools.as_array().cloned().unwrap_or_default());
          Value::Array(held)
        }
        None => frame_tools.clone(),
      };
    }
    let snapshot = &frame["message"];
    assert_eq!(content, snapshot["content"].as_str().unwrap_or(""), "draft text at frame {index}");
    assert_eq!(
      thinking,
      snapshot.get("thinking").and_then(Value::as_str).unwrap_or(""),
      "draft thinking at frame {index}"
    );
    if let Some(snapshot_tools) = snapshot.get("tools") {
      assert_eq!(tools, *snapshot_tools, "draft tools at frame {index}");
    }
  }
  assert!(actual.next().is_none(), "the feed sent frames the recording does not have");
}

/// Drop the snapshots that repeat their predecessor: an unchanged draft sends no frame.
fn without_repeated_snapshots(frames: &[Value]) -> Vec<Value> {
  let mut kept = Vec::new();
  let mut previous: Option<Value> = None;
  for frame in frames {
    if frame["type"] != "stream" {
      previous = None;
      kept.push(frame.clone());
      continue;
    }
    let snapshot = &frame["message"];
    let state = json!([snapshot["content"], snapshot.get("thinking"), snapshot.get("tools")]);
    if previous.as_ref() == Some(&state) {
      continue;
    }
    previous = Some(state);
    kept.push(frame.clone());
  }
  kept
}

/// Plain tool rows keep the frames that main produced before subagent cards existed.
///
/// The request has an assistant message with parallel tool calls and a user message whose two results attach to the
/// last row. It also has a long output that is trimmed, and top-level tool_use and tool_result events. The expected
/// frames were generated on 6784c2b303, before the aggregator learned about subagents.
#[test]
fn message_aggregator_keeps_plain_tool_row_frames() {
  let fixture: Value = serde_json::from_str(GOLDEN_PLAIN_TOOL_ROWS_FIXTURE).unwrap();
  assert_eq!(fixture["base_commit"], "6784c2b3036646c3a90ddfea094dc1f8934d9f48");
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let mut frames = Vec::new();
  for event in fixture["request"].as_array().unwrap() {
    frames.extend(aggregator.feed(event).unwrap());
  }
  frames.extend(aggregator.flush_pending());
  assert_recorded_drafts(frames, fixture["expected"].clone());
}

/// A running copy of the workspace's `fake_program` helper named `name`, whose `/proc/<pid>/exe` file name is `name`.
/// The copy plays the role `name` from the `probe.json` beside it and sleeps until the test stops it; a renamed copy
/// of the system sleep cannot serve, because where sleep is a multicall binary the copy exits at once. The fake
/// session cgroup lists its pid, and the delete's browser sweep reads that list.
fn sleep_stub(directory: &Path, name: &str, home: &Path) -> (Child, PathBuf) {
  let binary = directory.join(name);
  charliebot_shell_harness::copy_file(
    &charliebot_shell_harness::built_binary("fake_program"),
    &binary,
  );
  write_sleep_probe(directory, name);
  let child = charliebot_shell_harness::spawn(Command::new(&binary).env(CHARLIEBOT_HOME_ENV, home));
  wait_for_stub_home(&child, home);
  (child, binary)
}

/// The `probe.json` the stub copies read: the role `name` sleeps for the stub's whole run and then exits, so the
/// stub stays up until the test stops it. Roles already in the file keep their steps, and the rename swap keeps a
/// stub that reads the file after a later role joined from seeing a partial write.
fn write_sleep_probe(directory: &Path, name: &str) {
  let path = directory.join(PROBE_FILE_NAME);
  let mut roles: Map<String, Value> = fs::read_to_string(&path)
    .ok()
    .and_then(|text| serde_json::from_str(&text).ok())
    .unwrap_or_default();
  roles.insert(name.to_string(), json!([{"sleep_ms": 300_000}, {"exit": 0}]));
  atomic_write_text_renamed(&path, &Value::Object(roles).to_string())
    .expect("the probe steps are written");
}

/// Returns once `child`'s exec environment names `home` as its `CHARLIEBOT_HOME`. A `/proc/<pid>/environ` read just
/// after the spawn can show the parent's environment, which under an agent run names the real home, so a stop that
/// reads it counts the stub as another home's process. The stub's own environment shows the home once exec
/// completes. The deadline fails the test with the pid it waited for.
fn wait_for_stub_home(child: &Child, home: &Path) {
  let pid = child.id();
  let deadline = std::time::Instant::now() + Duration::from_secs(5);
  loop {
    if exec_environment_names_home(pid, home) {
      return;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "pid {pid} never showed {CHARLIEBOT_HOME_ENV}={} in its exec environment",
      home.display()
    );
    std::thread::sleep(Duration::from_millis(5));
  }
}

/// Whether `pid`'s exec environment holds `CHARLIEBOT_HOME` naming `home`. A process that is gone or still inside
/// its exec window reads as not naming it.
fn exec_environment_names_home(pid: u32, home: &Path) -> bool {
  let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else { return false };
  let mut entry = format!("{CHARLIEBOT_HOME_ENV}=").into_bytes();
  entry.extend_from_slice(home.as_os_str().as_encoded_bytes());
  environ.split(|byte| *byte == 0).any(|field| field == entry.as_slice())
}

/// The delete runs the session's browser sweep to completion. The chrome stub in the session's fake cgroup is dead
/// when `delete_session_permanently` returns, and the plain sleep beside it is not.
#[tokio::test]
#[ignore = "integration"]
async fn delete_session_permanently_ends_the_session_browsers_before_the_cgroup_cleanup() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let base = root.path().join("cgroup-base");
  let store = make_store(&home);
  fs::create_dir_all(home.join("sessions").join(SESSION_ID)).unwrap();
  let slice = charliebot_core::cgroup::agents_slice_dir(&base);
  let cgroup = charliebot_core::cgroup::session_cgroup_path(&slice, SESSION_ID);
  fs::create_dir_all(&cgroup).unwrap();
  let (mut browser, _) = sleep_stub(root.path(), "chrome", &home);
  let (mut bystander, _) = sleep_stub(root.path(), "sleeper", &home);
  fs::write(cgroup.join("cgroup.procs"), format!("{}\n{}\n", browser.id(), bystander.id()))
    .unwrap();

  {
    let _base_guard = charliebot_core::cgroup::use_test_cgroup_base_dir(base);
    assert!(store.delete_session_permanently(SESSION_ID).await.unwrap());
  }

  assert!(
    browser.try_wait().unwrap().is_some(),
    "the chrome stub ended before the delete returned"
  );
  assert!(bystander.try_wait().unwrap().is_none(), "the plain sleep stays");
  bystander.kill().unwrap();
  bystander.wait().unwrap();
}
