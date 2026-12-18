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

/// A run whose record names its failure is signed by that record, not by a stderr progress line that matches a cause.
/// The identifiers are redacted; the task id keeps its digits, which hold the `401` that the auth pattern matches.
#[test]
fn a_run_record_error_that_names_a_cause_ranks_ahead_of_a_progress_line_on_stderr() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-a");
  fs::create_dir_all(&run_dir).unwrap();
  let record = serde_json::json!({
    "id": "run-a",
    "kind": "work",
    "backend": "claude-haiku-main",
    "exit_code": -1,
    "ended_at": "2026-10-25T12:00:00Z",
    "error": "Rate limited (five_hour), resets at 1797577200",
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  let stderr = concat!(
    "inflight-files: skipped draft pull request #<n> on branch charliebot/task-1794922401-<hex> ",
    "(last updated <ts>): its files make no claim\n",
    "Terminated\n",
    "improve launch: exited 143 during the round start\n",
  );
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-10-18T00:00:00-07:00", "2026-11-02T00:00:00-08:00");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert!(signatures[0].signature.contains("five_hour"), "{signatures:?}");
  assert!(!signatures[0].signature.contains("inflight-files"), "{signatures:?}");
}

/// A several-line record error is an excerpt of the launch's progress lines, which match cause words too. It names no
/// cause, so the stderr cause stands and the progress line's class word never becomes the signature.
#[test]
fn a_several_line_record_error_names_no_cause_and_the_stderr_cause_stands() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-b");
  fs::create_dir_all(&run_dir).unwrap();
  let record = serde_json::json!({
    "id": "run-b",
    "kind": "work",
    "backend": "claude-haiku-main",
    "exit_code": -1,
    "ended_at": "2026-10-25T12:00:00Z",
    "error": concat!(
      "inflight-files: dropped the claim of worktree <path> (branch code-health/void-tags-single-home): ",
      "no task record names it\n",
      "improve launch: exited 143 during the round start",
    ),
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  let stderr = "Terminated\nimprove launch: exited 143 during the round start\n";
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-10-18T00:00:00-07:00", "2026-11-02T00:00:00-08:00");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert!(signatures[0].signature.contains("Terminated"), "{signatures:?}");
  assert!(!signatures[0].signature.contains("worktree"), "{signatures:?}");
}

/// Run de0a0339 whose record error is a launch's progress line over its refusal line. Its stderr holds the progress line
/// alone and no event exists, so the record names its refusal line, not the progress line above it.
#[test]
fn a_record_error_names_its_refusal_line_not_the_progress_line_above_it() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-d");
  fs::create_dir_all(&run_dir).unwrap();
  let progress =
    "improve launch: review backend claude-code-gemini-flash (cc-anthropic-compatible)";
  let record = serde_json::json!({
    "id": "run-d",
    "kind": "work",
    "backend": "codex-gpt-luna",
    "exit_code": 6,
    "ended_at": "2026-12-16T01:31:56Z",
    "error": format!(
      "{progress}\nimprove launch: the prompt file names no improve direction: dev/improve/rewrite-scan-perf.md"
    ),
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), format!("{progress}\n")).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-11T00:00:00Z", "2026-12-19T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert_eq!(
    signatures[0].signature,
    "run:work:6:improve launch: the prompt file names no improve direction: dev/improve/rewrite-scan-perf.md",
  );
}

/// Run 9f8f55d0 of a round that ended with exit 5. Its record error is the round's several lines, and its one error event
/// mirrors its stderr tail. Its progress lines carry a 401 inside a task id and a worktree word, and the round-end exit
/// line names the run.
#[test]
fn a_round_end_exit_names_a_run_whose_error_mirrors_its_progress_lines() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-c");
  fs::create_dir_all(&run_dir).unwrap();
  let progress = concat!(
    "improve launch: review backend <name> (<kind>)\n",
    "origin/main fetched <ts> into refs/improve/inflight/improve_code_style_ at <hex>\n",
    "inflight-files: skipped draft pull request #<n> on branch charliebot/task-1794922401-<hex> ",
    "(last updated <ts>): its files make no claim\n",
    "inflight-files: dropped the claim of worktree <path> (branch fix/<name>; the worktree stays on disk): ",
    "no task record names it\n",
    "warning: The last gc run reported the following. Please correct the root cause\n",
    "and remove .git/gc.log\n",
    "warning: There are too many unreachable loose objects; run 'git prune' to remove them.\n",
    "improve runner: the previous round still runs, so the direction clone keeps its checkout: <path>\n",
    "improve launch: exited 5 during the round end",
  );
  let events_path = run_dir.join("events.jsonl");
  let record = serde_json::json!({
    "id": "run-c",
    "kind": "work",
    "backend": "claude-haiku-ext-2",
    "exit_code": 5,
    "ended_at": "2026-12-18T06:21:12Z",
    "error": progress,
    "events_ref": events_path.to_string_lossy(),
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  let event = serde_json::json!({"type": "error", "content": progress});
  fs::write(&events_path, format!("{event}\n")).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), format!("{progress}\n")).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-11T00:00:00Z", "2026-12-19T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert_eq!(
    signatures[0].signature, "run:work:5:improve launch: exited <n> during the round end",
    "{signatures:?}"
  );
}
