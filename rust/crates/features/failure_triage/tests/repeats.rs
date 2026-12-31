//! The repeats a scan finds without a failed run, on made-up data: refused calls, shared blockers and failing jobs.

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use charliebot_failure_triage::{
  CollectedSignature, JudgeError, JudgeInput, JudgeRunner, Judgement, RowVerdict, ScanOptions,
  Source, Verdict, collect, scan,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Home {
  root: TempDir,
}

impl Home {
  fn new() -> Home {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("home")).unwrap();
    fs::create_dir_all(root.path().join("logs")).unwrap();
    fs::write(root.path().join("home").join("LESSONS.md"), "# LESSONS\n").unwrap();
    Home { root }
  }

  fn session(&self, session: &str) -> PathBuf {
    self.root.path().join("home").join("sessions").join(session)
  }

  fn append(&self, path: &Path, line: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
  }

  fn chat(&self, session: &str, event: Value) {
    self.append(&self.session(session).join("data").join("chat_events.jsonl"), &event.to_string());
  }

  /// A run that ended well on 2026-11-10 with the given event log and report.
  fn run(&self, session: &str, run: &str, events: &[Value], report: &str) {
    let dir = self.session(session).join("data").join("runs").join(run);
    fs::create_dir_all(&dir).unwrap();
    let log = dir.join("events.jsonl");
    for event in events {
      self.append(&log, &event.to_string());
    }
    let mut record =
      json!({"id": run, "kind": "work", "exit_code": 0, "ended_at": "2026-11-10T12:00:00Z"});
    if !events.is_empty() {
      record["events_ref"] = json!(log);
    }
    fs::write(dir.join("metadata.json"), record.to_string()).unwrap();
    if !report.is_empty() {
      fs::write(dir.join("report.md"), report).unwrap();
    }
  }

  fn options(&self, since: &str, until: &str) -> ScanOptions {
    ScanOptions::new(
      self.root.path().join("home"),
      self.root.path().join("logs"),
      Some(since),
      Some(until),
    )
    .unwrap()
  }

  fn day(&self) -> ScanOptions {
    self.options("2026-11-10T00:00:00Z", "2026-11-11T00:00:00Z")
  }

  fn rows(&self, options: &ScanOptions, source: Source) -> Vec<CollectedSignature> {
    let signatures = collect(options).unwrap().signatures;
    signatures.into_iter().filter(|row| row.source == source).collect()
  }
}

/// A refused call in either event shape: a message block, or a top-level tool result.
fn refused(index: usize) -> Value {
  let text =
    format!("PreToolUse:Bash hook error: `git log` is refused in /home/synthetic/repo-{index}.");
  let block =
    json!({"type": "tool_result", "tool_use_id": "call-1", "is_error": true, "content": text});
  if index.is_multiple_of(2) {
    json!({"type": "user", "message": {"role": "user", "content": [block]}})
  } else {
    block
  }
}

#[test]
fn a_call_refused_in_ten_runs_is_one_row_and_in_nine_runs_none() {
  let home = Home::new();
  for index in 0..9 {
    let call = json!({"type": "tool_use", "id": "call-1", "input": {"message": "private text"}});
    home.run("s", &format!("run-{index}"), &[call, refused(index), refused(index)], "");
  }
  assert!(home.rows(&home.day(), Source::Call).is_empty());

  let call = json!({"type": "tool_use", "id": "call-1", "input": {"message": "private text"}});
  home.run("s", "run-9", &[call, refused(9)], "");
  let rows = home.rows(&home.day(), Source::Call);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0].count, 10);
  assert!(rows[0].context.is_empty());
  assert!(rows[0].example_error.starts_with("19 calls in 10 runs: <cmd> is refused"), "{rows:?}");
}

#[test]
fn shell_output_without_an_exit_line_groups_by_its_report_line() {
  let home = Home::new();
  for index in 0..10 {
    let call = json!({"type": "tool_use", "id": "call-1", "input": {"command": "ls a b"}});
    let text = format!("/data/synthetic/{index}\nls: cannot access 'b': No such file or directory");
    let result =
      json!({"type": "tool_result", "tool_use_id": "call-1", "is_error": true, "content": text});
    home.run("s", &format!("run-{index}"), &[call, result], "");
  }

  let rows = home.rows(&home.day(), Source::Call);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert!(rows[0].signature.starts_with("call:ls: cannot access"), "{rows:?}");
}

/// Groups every blocker it is given under one cause, and calls every signature a decision.
struct GroupAll {
  answer: Result<String, String>,
}

impl JudgeRunner for GroupAll {
  fn judge<'a>(
    &'a self,
    _input: JudgeInput,
  ) -> Pin<Box<dyn Future<Output = Result<Judgement, JudgeError>> + 'a>> {
    Box::pin(async {
      Ok(Judgement {
        verdict: Verdict::NeedsDecision,
        why: String::new(),
        lessons_ref: None,
        fix_scope: String::new(),
      })
    })
  }

  fn group<'a>(
    &'a self,
    prompt: String,
  ) -> Pin<Box<dyn Future<Output = Result<String, JudgeError>> + 'a>> {
    let members: Vec<usize> = (1..=prompt.matches("### ").count()).collect();
    let answer = self
      .answer
      .clone()
      .map(|cause| json!({"groups": [{"cause": cause, "members": members}]}).to_string())
      .map_err(JudgeError::Call);
    Box::pin(async move { answer })
  }
}

#[tokio::test]
async fn three_tasks_stopped_by_one_cause_are_one_row_and_two_are_none() {
  let home = Home::new();
  let judge = GroupAll { answer: Ok("the push is refused".to_string()) };
  home.run("task-a", "run-a", &[], "BLOCKED: grant the push");
  // A second blocked run of one task counts that task once.
  home.run("task-a", "run-a2", &[], "**BLOCKED**: grant the push");
  home.run("task-b", "run-b", &[], "BLOCKED: grant the push");
  assert!(scan(&home.day(), &judge).await.unwrap().is_empty());

  let report = "review run c refused work run b\n\nReview verdict:\nBLOCKED: grant the push";
  home.run("task-c", "run-c", &[], report);
  let rows = scan(&home.day(), &judge).await.unwrap();
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!((rows[0].signature.as_str(), rows[0].count), ("blocker:the push is refused", 3));

  let failing = GroupAll { answer: Err("no member".to_string()) };
  let rows = scan(&home.day(), &failing).await.unwrap();
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0].verdict, RowVerdict::JudgeFailed);
  assert_eq!(rows[0].count, 3);
}

/// A handler job bound to session `cron` that failed `failures` times, one hour apart from 01:00 on 2026-11-10.
fn failing_job(failures: u32) -> Home {
  let home = Home::new();
  fs::create_dir_all(home.session("cron")).unwrap();
  fs::write(
    home.session("cron").join("metadata.json"),
    json!({"id": "cron", "task_schedule_slots": {"sweep": {}}}).to_string(),
  )
  .unwrap();
  for hour in 0..=failures {
    let status = if hour == 0 { "ok" } else { "error" };
    home.chat(
      "cron",
      json!({"type": "handler_result", "task": "sweep", "status": status, "message": "host unreachable",
        "timestamp": format!("2026-11-10T{hour:02}:00:00+00:00")}),
    );
  }
  home
}

#[test]
fn a_streak_is_a_row_only_in_the_window_that_holds_its_first_third_or_ninth_failure() {
  // Each window holds only the streak's newest failure, the `failures`th.
  for (failures, row) in [(1, true), (2, false), (3, true), (9, true), (10, false)] {
    let home = failing_job(failures);
    let since = format!("2026-11-10T{failures:02}:00:00Z");
    let rows = home.rows(&home.options(&since, "2026-11-11T00:00:00Z"), Source::Job);
    assert_eq!(rows.len(), usize::from(row), "{failures}: {rows:?}");
    if row {
      assert_eq!(rows[0].signature, "job:sweep");
      assert_eq!(rows[0].count, failures as usize);
    }
  }
}

#[test]
fn a_streak_ends_at_a_success_that_only_the_server_log_names() {
  let home = failing_job(1);
  for hour in [2, 3] {
    home.append(
      &home.root.path().join("logs").join("server_20261110_000000.log"),
      &format!("2026-11-10 {hour:02}:00:00.000Z [info     ] cron/fire_log.rs:1 scheduled_fire_delivered task=sweep"),
    );
  }
  let rows = home.rows(&home.day(), Source::Job);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert!(rows[0].example_error.contains(", ended: host unreachable"), "{rows:?}");
}

#[test]
fn a_handler_failure_is_one_row_not_a_log_row_too() {
  let home = failing_job(1);
  home.append(
    &home.root.path().join("logs").join("server_20261110_000000.log"),
    "2026-11-10 01:00:00.000Z [error    ] cron/scheduler.rs:1 handler_task_error task=sweep error='host unreachable'",
  );
  let signatures = collect(&home.day()).unwrap().signatures;
  assert_eq!(signatures.len(), 1, "{signatures:?}");
  assert_eq!(signatures[0].source, Source::Job);
}

#[test]
fn a_prompt_round_fails_with_the_worker_it_delegated() {
  let home = Home::new();
  for (session, meta) in [
    ("cron", json!({"id": "cron", "task_schedule_slots": {"improve": {}}})),
    ("leaf", json!({"id": "leaf", "task_parent_id": "cron", "created_at": "2026-11-10T01:01:00Z"})),
  ] {
    fs::create_dir_all(home.session(session)).unwrap();
    fs::write(home.session(session).join("metadata.json"), meta.to_string()).unwrap();
  }
  let trigger = "cron:improve:2026-11-10T01:00:00+00:00";
  home.chat(
    "cron",
    json!({"id": trigger, "type": "scheduled_trigger", "timestamp": "2026-11-10T01:00:00+00:00"}),
  );
  home.chat(
    "cron",
    json!({"type": "run_finished", "run_id": "turn", "outcome": "success", "input_event_ids": [trigger],
      "timestamp": "2026-11-10T01:02:00+00:00"}),
  );
  home.chat(
    "leaf",
    json!({"type": "task_created", "request_id": "cron:improve:2026-11-10T01:01:00+00:00:leaf",
      "timestamp": "2026-11-10T01:01:00+00:00"}),
  );
  home.chat(
    "leaf",
    json!({"type": "run_finished", "run_id": "work", "outcome": "failed", "timestamp": "2026-11-10T01:30:00+00:00"}),
  );
  home.chat(
    "leaf",
    json!({"type": "run_finished", "run_id": "retry", "outcome": "success", "timestamp": "2026-11-11T01:30:00Z"}),
  );
  let rows = home.rows(&home.day(), Source::Job);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0].examples, vec!["work".to_string()]);
}

/// How the worker of one round of the job `improve` ended. A failed one holds its record's exit code and error text.
#[derive(Clone, Copy)]
enum Worker {
  Succeeded,
  Failed(i32, &'static str),
}

const SKIPPED: Worker =
  Worker::Failed(10, "improve launch: capacity-skip: the round was not started");
const FAILED: Worker = Worker::Failed(1, "host unreachable");

/// The job `improve`, one round an hour from 01:00 on 2026-11-10: a turn that succeeded, then the round's workers.
fn improve_rounds(rounds: &[&[Worker]]) -> Home {
  let home = Home::new();
  let bind = |session: &str, meta: Value| {
    fs::create_dir_all(home.session(session)).unwrap();
    fs::write(home.session(session).join("metadata.json"), meta.to_string()).unwrap();
  };
  bind("cron", json!({"id": "cron", "task_schedule_slots": {"improve": {}}}));
  for (round, workers) in rounds.iter().enumerate() {
    let hour = round + 1;
    let at = |minute: u32| format!("2026-11-10T{hour:02}:{minute:02}:00+00:00");
    let trigger = format!("cron:improve:{}", at(0));
    home.chat("cron", json!({"id": trigger, "type": "scheduled_trigger", "timestamp": at(0)}));
    home.chat(
      "cron",
      json!({"type": "run_finished", "run_id": format!("turn-{hour}"), "outcome": "success",
        "input_event_ids": [trigger], "timestamp": at(1)}),
    );
    for (index, worker) in workers.iter().enumerate() {
      let leaf = format!("leaf-{hour}-{index}");
      let run = format!("work-{hour}-{index}");
      bind(&leaf, json!({"id": leaf, "task_parent_id": "cron", "created_at": at(2)}));
      let request = format!("cron:improve:{}:leaf", at(2));
      home.chat(&leaf, json!({"type": "task_created", "request_id": request, "timestamp": at(2)}));
      let outcome = match *worker {
        Worker::Succeeded => "success",
        Worker::Failed(code, error) => {
          let dir = home.session(&leaf).join("data").join("runs").join(&run);
          fs::create_dir_all(&dir).unwrap();
          let record = json!({"id": run, "kind": "work", "exit_code": code, "error": error,
            "ended_at": at(3)});
          fs::write(dir.join("metadata.json"), record.to_string()).unwrap();
          "failed"
        }
      };
      home.chat(
        &leaf,
        json!({"type": "run_finished", "run_id": run, "outcome": outcome, "timestamp": at(3)}),
      );
    }
  }
  home
}

/// The failure count of each `job` row of the day.
fn job_counts(rounds: &[&[Worker]]) -> Vec<usize> {
  let home = improve_rounds(rounds);
  home.rows(&home.day(), Source::Job).iter().map(|row| row.count).collect()
}

#[test]
fn a_round_skipped_for_capacity_neither_adds_to_a_streak_nor_ends_one() {
  assert!(job_counts(&[&[SKIPPED], &[SKIPPED], &[SKIPPED]]).is_empty());
  assert_eq!(job_counts(&[&[FAILED], &[SKIPPED], &[FAILED]]), [2]);
  assert_eq!(job_counts(&[&[Worker::Succeeded], &[SKIPPED], &[FAILED]]), [1]);
}

#[test]
fn only_the_marker_with_its_exit_code_on_every_failed_run_skips_a_round() {
  assert_eq!(job_counts(&[&[Worker::Failed(10, "host unreachable")]]), [1]);
  assert_eq!(job_counts(&[&[Worker::Failed(1, "the capacity-skip test failed")]]), [1]);
  let home = improve_rounds(&[&[SKIPPED, FAILED]]);
  let rows = home.rows(&home.day(), Source::Job);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert!(rows[0].example_error.ends_with("host unreachable"), "{rows:?}");
}

/// Run ea49abd9 of the 2026-12-31 scan: a round the improve runner refused because its evidence directory already
/// exists. The record's error is the stderr tail's last characters, mostly progress lines. The job row's example
/// names the refusal.
#[test]
fn a_round_the_runner_refused_names_the_refusal_in_the_job_row() {
  let home = Home::new();
  fs::create_dir_all(home.session("cron")).unwrap();
  fs::write(
    home.session("cron").join("metadata.json"),
    json!({"id": "cron", "task_schedule_slots": {"improve-decoupling": {}}}).to_string(),
  )
  .unwrap();
  fs::create_dir_all(home.session("leaf")).unwrap();
  fs::write(
    home.session("leaf").join("metadata.json"),
    json!({"id": "leaf", "task_parent_id": "cron", "created_at": "2026-11-10T01:02:00+00:00"})
      .to_string(),
  )
  .unwrap();
  let trigger = "cron:improve-decoupling:2026-11-10T01:00:00+00:00";
  home.chat(
    "cron",
    json!({"id": trigger, "type": "scheduled_trigger", "timestamp": "2026-11-10T01:00:00+00:00"}),
  );
  home.chat(
    "cron",
    json!({"type": "run_finished", "run_id": "turn-1", "outcome": "success",
      "input_event_ids": [trigger], "timestamp": "2026-11-10T01:01:00+00:00"}),
  );
  home.chat(
    "leaf",
    json!({"type": "task_created",
      "request_id": "cron:improve-decoupling:2026-11-10T01:02:00+00:00:leaf",
      "timestamp": "2026-11-10T01:02:00+00:00"}),
  );
  home.chat(
    "leaf",
    json!({"type": "run_finished", "run_id": "work-1", "outcome": "failed",
      "timestamp": "2026-11-10T01:03:00+00:00"}),
  );
  let run_dir = home.session("leaf").join("data").join("runs").join("work-1");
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
  let record = json!({"id": "work-1", "kind": "work", "exit_code": 1, "error": error,
    "ended_at": "2026-11-10T01:03:00+00:00"});
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  fs::write(run_dir.join("agent.stderr.log"), stderr).unwrap();
  let rows = home.rows(&home.day(), Source::Job);
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0].signature, "job:improve-decoupling");
  assert!(
    rows[0].example_error.contains("the round's evidence directory already exists"),
    "{rows:?}"
  );
}
