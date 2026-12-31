//! A scan's window places each failed run by the run's `ended_at`, not by the time its record file was written.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use charliebot_failure_triage::{CollectedSignature, ScanOptions, collect};
use jiff::Timestamp;
use tempfile::TempDir;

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
  collect(&options).unwrap().signatures
}

fn store_root() -> (TempDir, PathBuf, PathBuf) {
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

/// Run f03dd1df whose record error is the last 500 characters of a stderr that holds progress lines alone. The cut
/// falls inside an `inflight-files:` line, so the record's first line keeps only the end of that line; it is still
/// progress, and no cause remains.
#[test]
fn a_record_error_of_only_progress_lines_names_no_cause() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-e");
  fs::create_dir_all(&run_dir).unwrap();
  let stderr = concat!(
    "improve launch: review backend claude-code-gemini-flash (cc-anthropic-compatible)\n",
    "origin/main fetched 2026-12-18T06:18:58Z into refs/improve/inflight/improve_code_style_ at 61e0eb4f\n",
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a ",
    "(last updated 2026-11-17T13:34:20Z): its files make no claim\n",
    "inflight-files: dropped the claim of branch charliebot/task-1797956641-5fafaa17 ",
    "(merged pull request #1234 at 2026-12-22T01:02:03Z): no commit of the branch is later than the merge\n",
    "improve runner: the launch directory /home/synthetic/improve/launch/round-1 is kept: ",
    "the round facts are not all in the evidence directory\n",
    "inflight-files: dropped the claim of worktree /home/synthetic/.charliebot/worktrees/charliebot-task-",
    "1797956641-5fafaa17 (branch charliebot/task-1797956641-5fafaa17; the worktree stays on disk): ",
    "no task record names it\n",
  );
  let trimmed = stderr.trim_end();
  let error = &trimmed[trimmed.len() - 500..];
  assert!(!error.starts_with("inflight-files:"), "{error}");
  let record = serde_json::json!({
    "id": "run-e",
    "kind": "work",
    "backend": "claude-haiku-main",
    "exit_code": -1,
    "ended_at": "2026-12-18T06:21:12Z",
    "error": error,
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-11T00:00:00Z", "2026-12-19T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert_eq!(signatures[0].signature, "run:work:-1:no-cause:claude-haiku-main");
}

/// The same record with one sentence before the stderr text: the sentence names the cause and no part of the cut
/// progress line does.
#[test]
fn a_sentence_before_the_cut_progress_lines_is_the_signature() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-f");
  fs::create_dir_all(&run_dir).unwrap();
  let stderr = concat!(
    "improve launch: review backend claude-code-gemini-flash (cc-anthropic-compatible)\n",
    "origin/main fetched 2026-12-18T06:18:58Z into refs/improve/inflight/improve_code_style_ at 61e0eb4f\n",
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a ",
    "(last updated 2026-11-17T13:34:20Z): its files make no claim\n",
    "inflight-files: dropped the claim of branch charliebot/task-1797956641-5fafaa17 ",
    "(merged pull request #1234 at 2026-12-22T01:02:03Z): no commit of the branch is later than the merge\n",
    "improve runner: the launch directory /home/synthetic/improve/launch/round-1 is kept: ",
    "the round facts are not all in the evidence directory\n",
    "inflight-files: dropped the claim of worktree /home/synthetic/.charliebot/worktrees/charliebot-task-",
    "1797956641-5fafaa17 (branch charliebot/task-1797956641-5fafaa17; the worktree stays on disk): ",
    "no task record names it\n",
  );
  let trimmed = stderr.trim_end();
  let error = format!(
    "the run's process ended before its exit was recorded\n{}",
    &trimmed[trimmed.len() - 500..]
  );
  let record = serde_json::json!({
    "id": "run-f",
    "kind": "work",
    "backend": "claude-haiku-main",
    "exit_code": -1,
    "ended_at": "2026-12-18T06:21:12Z",
    "error": error,
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-11T00:00:00Z", "2026-12-19T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert!(
    signatures[0].signature.contains("process ended before its exit was recorded"),
    "{signatures:?}"
  );
  assert!(!signatures[0].signature.contains("charliebot/task"), "{signatures:?}");
  assert!(!signatures[0].signature.contains("inflight-files"), "{signatures:?}");
}

/// A record whose first line is the cut end of a failure line keeps that line as its cause: the match against the
/// stderr tail's progress lines drops only progress lines.
#[test]
fn a_record_error_that_is_the_cut_end_of_a_failure_line_keeps_it_as_its_cause() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-g");
  fs::create_dir_all(&run_dir).unwrap();
  let failure = "zz-cut-marker-abcdefghijklmnopqrstuvwxyz the synthetic fixture build crashed while linking the \
                 final binary and the launcher stopped waiting for its report";
  let stderr = format!(
    "{}\n{}\n{}\n{}\n{}\n",
    "improve launch: review backend claude-code-gemini-flash (cc-anthropic-compatible)",
    "origin/main fetched 2026-12-18T06:18:58Z into refs/improve/inflight/improve_code_style_ at 61e0eb4f",
    failure,
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a (last \
     updated 2026-11-17T13:34:20Z): its files make no claim",
    "inflight-files: dropped the claim of worktree /home/synthetic/.charliebot/worktrees/charliebot-task-\
     1797956641-5fafaa17 (branch charliebot/task-1797956641-5fafaa17; the worktree stays on disk): no task \
     record names it",
  );
  let trimmed = stderr.trim_end();
  let error = &trimmed[trimmed.len() - 500..];
  assert!(error.starts_with("pqrstuvwxyz"), "{error}");
  let record = serde_json::json!({
    "id": "run-g",
    "kind": "work",
    "backend": "claude-haiku-main",
    "exit_code": -1,
    "ended_at": "2026-12-18T06:21:12Z",
    "error": error,
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-11T00:00:00Z", "2026-12-19T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert!(signatures[0].signature.contains("synthetic fixture build crashed"), "{signatures:?}");
  assert!(!signatures[0].signature.contains("cut-marker"), "{signatures:?}");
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
    "improve runner: the launch directory <path> is kept: the round facts are not all in the evidence directory\n",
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

/// Run ea49abd9 of the 2026-12-31 scan: the runner refused the round because its evidence directory already exists,
/// and the launch then reported its exit. The record's error is the stderr tail's last characters, cut inside the
/// fetch line. The refusal is a failure line, so the run row names it ahead of the launch's exit, with the directory
/// normalized.
#[test]
fn a_runner_refusal_names_its_reason_in_the_run_signature() {
  let (_root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-h");
  fs::create_dir_all(&run_dir).unwrap();
  let stderr = concat!(
    "improve launch: review backend claude-opus-dataset (cc-claude)\n",
    "origin/main fetched 2026-12-31T07:47:19Z into refs/improve/inflight/improve_decoupling_ at ",
    "c5592c96d0bf0c839230bae77c2271b9b0c4c6e2\n",
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a ",
    "(last updated 2026-11-17T13:34:20Z): its files make no claim\n",
    "Running as unit: improve-decoupling.scope; invocation ID: 4e2f306bce9e49a988975c4b4c1e2cb2\n",
    "improve runner: the round's evidence directory already exists: ",
    "/home/synthetic/improve/decoupling/evidence/20261231T0747Z\n",
    "improve launch: exited 1 during the round end\n",
  );
  let trimmed = stderr.trim_end();
  let error = &trimmed[trimmed.len() - 500..];
  assert!(error.starts_with("refs/improve/inflight/"), "{error}");
  let events_path = run_dir.join("events.jsonl");
  let record = serde_json::json!({
    "id": "run-h",
    "kind": "work",
    "backend": "claude-sonnet-5-low-ext-5",
    "exit_code": 1,
    "ended_at": "2026-12-31T07:47:56.068021Z",
    "error": error,
    "events_ref": events_path.to_string_lossy(),
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  let event = serde_json::json!({"type": "error", "content": trimmed});
  fs::write(&events_path, format!("{event}\n")).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-31T00:00:00Z", "2027-01-01T00:00:00Z");
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert_eq!(
    signatures[0].signature,
    "run:work:1:improve runner: the round's evidence directory already exists: <path> improve launch: exited <n> during the round end",
    "{signatures:?}"
  );
}

/// Run 93ffef4a of the 12-21 window: a swe-pro manager turn the silence limit killed before its print-mode capture
/// wrote `agent.raw.ndjson`. Its record names that log through `result_ref`, and the file is absent, so the run is
/// collected with no events: the record's `error` names the cause and the material names the missing log.
#[test]
fn a_run_whose_named_event_log_is_missing_is_collected_with_its_record_error() {
  let (_root, home, log_dir) = store_root();
  write_store(
    &home,
    &[SyntheticRun {
      id: "run-ok",
      ended_at: Some("2026-12-20T10:00:00Z"),
      file_modified: "2026-12-20T10:00:00Z",
      result_error: "the normal run failed",
    }],
  );
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-missing");
  fs::create_dir_all(&run_dir).unwrap();
  let missing_log = run_dir.join("agent.raw.ndjson");
  let record = serde_json::json!({
    "id": "run-missing",
    "kind": "manager_turn",
    "backend": "swe-pro",
    "exit_code": 1,
    "ended_at": "2026-12-20T17:56:14Z",
    "error": "agent turn ended at the silence limit: no progress for 3600 s; last progress at 2026-12-20T17:01:14Z",
    "events_ref": null,
    "result_ref": missing_log.to_string_lossy(),
  });
  let record_file = run_dir.join("metadata.json");
  fs::write(&record_file, record.to_string()).unwrap();
  let modified: SystemTime = "2026-12-20T17:56:14Z".parse::<Timestamp>().unwrap().into();
  File::options().write(true).open(&record_file).unwrap().set_modified(modified).unwrap();
  let signatures = scan(&home, &log_dir, "2026-12-20T00:00:00Z", "2026-12-21T00:00:00Z");
  assert_eq!(signatures.len(), 2, "{signatures:?}");
  let missing = signatures
    .iter()
    .find(|group| group.examples.iter().any(|example| example == "run-missing"))
    .expect("the missing-log run is collected");
  assert!(
    missing.signature.starts_with("run:manager_turn:1:agent turn ended at the silence limit"),
    "{missing:?}"
  );
  assert!(!missing.signature.contains("missing"), "{missing:?}");
  assert!(missing.example_error.contains("agent turn ended at the silence limit"), "{missing:?}");
  assert!(missing.example_error.contains("which is missing"), "{missing:?}");
  assert!(missing.example_error.contains("agent.raw.ndjson"), "{missing:?}");
  let normal = signatures
    .iter()
    .find(|group| group.examples.iter().any(|example| example == "run-ok"))
    .expect("the normal run is collected");
  assert!(normal.signature.contains("the normal run failed"), "{normal:?}");
}

/// A named event log that exists but cannot be read is an error that names the file: only a missing log is collected.
#[test]
fn a_named_event_log_that_cannot_be_read_is_an_error() {
  let (_root, home, log_dir) = store_root();
  write_store(
    &home,
    &[SyntheticRun {
      id: "run-a",
      ended_at: Some("2026-12-20T10:00:00Z"),
      file_modified: "2026-12-20T10:00:00Z",
      result_error: "the run failed",
    }],
  );
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-a");
  let events = run_dir.join("events.jsonl");
  fs::set_permissions(&events, Permissions::from_mode(0o000)).unwrap();
  let options =
    ScanOptions::new(home, log_dir, Some("2026-12-20T00:00:00Z"), Some("2026-12-21T00:00:00Z"))
      .unwrap();
  let error = collect(&options).unwrap_err();
  assert!(format!("{error:#}").contains(&events.display().to_string()), "{error:#}");
}

/// A named event log under a directory that cannot be searched fails its stat with a permission error. That error
/// stays an error and is not read as a missing log.
#[test]
fn a_named_event_log_whose_stat_fails_is_an_error_not_a_missing_log() {
  let (root, home, log_dir) = store_root();
  let run_dir = home.join("sessions").join("triage").join("data").join("runs").join("run-locked");
  fs::create_dir_all(&run_dir).unwrap();
  let locked = root.path().join("locked");
  fs::create_dir_all(&locked).unwrap();
  let unstattable = locked.join("events.jsonl");
  fs::write(&unstattable, "{}").unwrap();
  let record = serde_json::json!({
    "id": "run-locked",
    "kind": "work",
    "backend": "synthetic",
    "exit_code": 1,
    "ended_at": "2026-12-20T17:56:14Z",
    "events_ref": unstattable.to_string_lossy(),
  });
  let record_file = run_dir.join("metadata.json");
  fs::write(&record_file, record.to_string()).unwrap();
  let modified: SystemTime = "2026-12-20T17:56:14Z".parse::<Timestamp>().unwrap().into();
  File::options().write(true).open(&record_file).unwrap().set_modified(modified).unwrap();
  fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
  let options =
    ScanOptions::new(home, log_dir, Some("2026-12-20T00:00:00Z"), Some("2026-12-21T00:00:00Z"))
      .unwrap();
  let result = collect(&options);
  fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
  let error = result.unwrap_err();
  assert!(format!("{error:#}").contains("stating"), "{error:#}");
  assert!(format!("{error:#}").contains(&unstattable.display().to_string()), "{error:#}");
}
