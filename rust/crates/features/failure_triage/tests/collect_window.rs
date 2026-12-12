//! A scan's window places each failed run by the run's `ended_at`, not by the time its record file was written.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use charliebot_failure_triage::{CollectedSignature, ScanOptions, collect};
use jiff::Timestamp;

/// A synthetic failed run: its record's end, the time its record file was last written, and its error text.
struct SyntheticRun {
  id: &'static str,
  ended_at: Option<&'static str>,
  file_modified: &'static str,
  result_error: &'static str,
}

fn write_store(home: &Path, runs: &[SyntheticRun]) {
  for run in runs {
    let session = home.join("sessions").join("triage").join("data");
    let run_dir = session.join("runs").join(run.id);
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(session.join("chat_events.jsonl"), "").unwrap();
    let events_path = run_dir.join("events.jsonl");
    let result =
      serde_json::json!({"type": "result", "is_error": true, "result": run.result_error});
    fs::write(&events_path, format!("{result}\n")).unwrap();
    let mut record = serde_json::json!({
      "id": run.id,
      "kind": "work",
      "backend": "synthetic",
      "exit_code": 1,
      "events_ref": events_path.to_string_lossy(),
    });
    if let Some(ended_at) = run.ended_at {
      record["ended_at"] = serde_json::json!(ended_at);
    }
    let record_file = run_dir.join("metadata.json");
    fs::write(&record_file, record.to_string()).unwrap();
    let modified: SystemTime = run.file_modified.parse::<Timestamp>().unwrap().into();
    File::options().write(true).open(&record_file).unwrap().set_modified(modified).unwrap();
  }
}

fn scan(home: &Path, log_dir: &Path, since: &str, until: &str) -> Vec<CollectedSignature> {
  let options =
    ScanOptions::new(home.to_path_buf(), log_dir.to_path_buf(), Some(since), Some(until)).unwrap();
  collect(&options).unwrap()
}

fn store_root() -> (tempfile::TempDir, PathBuf, PathBuf) {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let log_dir = root.path().join("logs");
  fs::create_dir_all(&home).unwrap();
  fs::create_dir_all(&log_dir).unwrap();
  (root, home, log_dir)
}

#[test]
fn a_run_is_placed_in_the_window_by_its_end_not_by_its_file_time() {
  let (_root, home, log_dir) = store_root();
  write_store(
    &home,
    &[
      // Ended inside the window, its file written long after it.
      SyntheticRun {
        id: "run-a",
        ended_at: Some("2026-11-19T20:15:22.417126Z"),
        file_modified: "2026-11-25T00:00:00Z",
        result_error: "run a failed",
      },
      // Ended before the window, its file written inside it: the old window counted it.
      SyntheticRun {
        id: "run-b",
        ended_at: Some("2026-10-26T08:35:28.272050Z"),
        file_modified: "2026-11-19T18:00:00Z",
        result_error: "run b failed",
      },
      // Ended exactly at the window's end, which is outside it.
      SyntheticRun {
        id: "run-c",
        ended_at: Some("2026-11-20T16:07:00Z"),
        file_modified: "2026-11-19T18:00:00Z",
        result_error: "run c failed",
      },
      // Ended exactly at the window's start, which is inside it.
      SyntheticRun {
        id: "run-d",
        ended_at: Some("2026-11-19T16:08:00Z"),
        file_modified: "2026-11-19T16:08:00Z",
        result_error: "run d failed",
      },
      // Has no end yet, so no window holds it.
      SyntheticRun {
        id: "run-e",
        ended_at: None,
        file_modified: "2026-11-19T18:00:00Z",
        result_error: "run e failed",
      },
    ],
  );
  let signatures = scan(&home, &log_dir, "2026-11-19T16:08:00Z", "2026-11-20T16:07:00Z");
  let mut found: Vec<(&str, usize)> =
    signatures.iter().map(|group| (group.signature.as_str(), group.count)).collect();
  found.sort();
  assert_eq!(found, vec![("run:work:1:run a failed", 1), ("run:work:1:run d failed", 1)]);
}

#[test]
fn an_old_failure_written_inside_a_later_window_counts_in_its_own_window_only() {
  let (_root, home, log_dir) = store_root();
  write_store(
    &home,
    &[SyntheticRun {
      id: "run-old",
      ended_at: Some("2026-10-26T08:35:28.272050Z"),
      file_modified: "2026-11-19T18:00:00Z",
      result_error: "Failed to authenticate. API Error: 403 synthetic",
    }],
  );
  let later = scan(&home, &log_dir, "2026-11-19T16:08:00Z", "2026-11-20T16:07:00Z");
  assert!(later.is_empty(), "{later:?}");
  let own = scan(&home, &log_dir, "2026-10-26T00:00:00Z", "2026-10-27T00:00:00Z");
  assert_eq!(own.len(), 1, "{own:?}");
  assert_eq!(own[0].count, 1);
}
