mod dispatch_support;
#[allow(dead_code)]
mod process_guard;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::proc_identity;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::SequenceCompletion;
use charliebot_store::control_events::{self, ACTOR_AGENT, ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, TaskType, UtcDateTime};
use charliebot_store::run_records::{
  RunKind, RunOutcome, RunOutcomeKind, RunRecord, terminal_outcome,
};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::{CreateTask, StoreError, StoreResult, TaskCaller, layout};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::completion::{
  CompletionEvidence, LandingEvidence, PendingTriggerCancel, SequenceCloseOutcome, TaskCompletion,
};
use charliebot_tasks::dispatch::{DispatchExecutor, Dispatcher};
use charliebot_tasks::routes;
use charliebot_tasks::session_archive::{interleave, point};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::recovery_support::task_spec_markdown;
use charliebot_tasks::test_support::{
  FailingPendingTriggers, NoPendingTriggers, task_runtime_with_triggers,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use dispatch_support::{Harness, ScriptedExecutor, new_run, register_run};
use process_guard::ProcessGroupGuard;

const ACCESS_KEY: &str = "synthetic-access-key";

/// Serializes the tests in one test process that install a test cgroup base or read the real one: the base is one
/// process-wide slot. The lock does not reach the other test processes that nextest runs beside this one.
static CGROUP_BASE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Removes the empty session cgroup of a test that reads the real cgroup base, when the test ends, including when an
/// assertion fails first. A cgroup that still lists a process is kept.
struct RemoveSessionCgroup {
  base: std::path::PathBuf,
  session_id: String,
}

impl Drop for RemoveSessionCgroup {
  fn drop(&mut self) {
    charliebot_core::cgroup::cleanup_session_cgroup(&self.base, &self.session_id);
  }
}

struct WakeCountingExecutor(Arc<AtomicUsize>);

impl DispatchExecutor for WakeCountingExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      self.0.fetch_add(1, Ordering::SeqCst);
      Ok(None)
    })
  }
}

struct CompletionHarness {
  base: Harness,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  completion: Arc<TaskCompletion>,
  dispatcher: Arc<Dispatcher>,
}

impl CompletionHarness {
  fn new() -> Self {
    Self::with_pending_triggers(Arc::new(NoPendingTriggers))
  }

  fn with_pending_triggers(pending_triggers: Arc<dyn PendingTriggerCancel>) -> Self {
    let base = Harness::new();
    let features = Arc::clone(&base.features);
    let tasks = task_runtime_with_triggers(Arc::clone(&features), pending_triggers);
    tasks.dispatch.set_executor(None);
    Self {
      base,
      features,
      completion: Arc::clone(&tasks.completion),
      dispatcher: Arc::clone(&tasks.dispatch),
      tasks,
    }
  }

  async fn create_with_task(
    &self,
    request_id: &str,
    parent: Option<&str>,
    profile: TaskProfile,
    name: &str,
    task: TaskSpec,
  ) -> charliebot_store::metadata::SessionMetadata {
    self
      .base
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile,
          task: Some(task),
          name: Some(name.to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .expect("task node with spec is created")
  }

  async fn register_record(&self, run: RunRecord) {
    let guard = self.base.store.control_lock().await;
    let session_id = run.session_id.clone();
    self
      .base
      .store
      .register_run_locked(&guard, &session_id, run, None)
      .await
      .expect("run record is registered");
  }

  async fn finish(&self, session_id: &str, run_id: &str, outcome: RunOutcomeKind) {
    self
      .dispatcher
      .finish_run(session_id, run_id, RunOutcome::new(outcome))
      .await
      .expect("run finish fact is written");
  }

  async fn post(&self, path: &str, payload: Value) -> (StatusCode, Value) {
    let response = routes::routes(&self.tasks)
      .oneshot(
        Request::builder()
          .method(Method::POST)
          .uri(path)
          .header(header::CONTENT_TYPE, "application/json")
          .body(Body::from(payload.to_string()))
          .expect("request is valid"),
      )
      .await
      .expect("router answers request");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("response body reads");
    let value = serde_json::from_slice(&body).expect("route returns JSON");
    (status, value)
  }
}

fn agent(session_id: &str, run_id: &str) -> CallerIdentity {
  CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: session_id.to_string(),
      run_id: run_id.to_string(),
      agent: "synthetic".into(),
    },
  }
}

fn evidence(summary: &str, result_refs: &[&str], run_ids: &[&str]) -> CompletionEvidence {
  CompletionEvidence {
    summary: summary.to_string(),
    result_refs: result_refs.iter().map(|value| (*value).to_string()).collect(),
    run_ids: run_ids.iter().map(|value| (*value).to_string()).collect(),
    review_run_ids: Vec::new(),
    landing: None,
    user_finished: false,
  }
}

fn live_run(session_id: &str, run_id: &str, kind: RunKind) -> RunRecord {
  let mut run = new_run(session_id, run_id);
  run.kind = kind;
  run.pid = Some(std::process::id());
  run.pid_start =
    Some(proc_identity::read_pid_stat(std::process::id()).expect("test process exists").pid_start);
  run.started_at = Some(UtcDateTime::now());
  run
}

fn iteration_run(session_id: &str, run_id: &str) -> RunRecord {
  let mut run = live_run(session_id, run_id, RunKind::Iteration);
  run.sequence_ref = Some(charliebot_store::run_records::SequenceRef {
    kind: "improve".to_string(),
    owner_ref: "improve:synthetic".to_string(),
    position: 0,
  });
  run
}

fn create_request(
  request_id: &str,
  parent_id: Option<&str>,
  profile: TaskProfile,
  task: Option<TaskSpec>,
) -> CreateTask {
  // A worker's task text is its Goal source, so a worker request with none gets one named by its request id.
  let task = task.or_else(|| {
    (profile == TaskProfile::Worker)
      .then(|| TaskSpec { goal: request_id.to_string(), ..TaskSpec::default() })
  });
  CreateTask {
    request_id: request_id.to_string(),
    task_parent_id: parent_id.map(str::to_string),
    profile,
    task,
    name: Some(format!("Synthetic {request_id}")),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  }
}

fn git(repo: &Path, args: &[&str]) -> std::process::Output {
  Command::new("git").arg("-C").arg(repo).args(args).output().expect("git is installed")
}

fn synthetic_git_repo(path: &Path) -> String {
  fs::create_dir(path).expect("synthetic repository directory is created");
  assert!(git(path, &["init", "-q", "-b", "main"]).status.success());
  assert!(git(path, &["config", "user.email", "synthetic@example.test"]).status.success());
  assert!(git(path, &["config", "user.name", "Synthetic"]).status.success());
  fs::write(path.join("result.txt"), "synthetic result\n").expect("synthetic file is written");
  assert!(git(path, &["add", "."]).status.success());
  assert!(git(path, &["commit", "-q", "-m", "synthetic result"]).status.success());
  String::from_utf8(git(path, &["rev-parse", "HEAD"]).stdout)
    .expect("synthetic git hash is UTF-8")
    .trim()
    .to_string()
}

fn write_landing_record(
  h: &CompletionHarness,
  session_id: &str,
  state: &str,
  base: &str,
  sha: &str,
) {
  let path = h.base.store.session_dir(session_id).join("landing.json");
  let pushed_at = matches!(state, "landed" | "landed-no-ci").then_some("2026-01-01T00:00:00Z");
  fs::write(
    path,
    json!({
      "state": state,
      "repo": "synthetic/repo",
      "base": base,
      "sha": sha,
      "pr_url": null,
      "checks": [],
      "head_pushed_at": "2026-01-01T00:00:00Z",
      "pushed_at": pushed_at,
      "rebase_retries": 0,
      "queue_ref": null,
      "base_before": null,
      "fix_rounds": 0,
      "prior_write": null,
      "new_failures": null,
      "screenshot_check": null,
      "error": null
    })
    .to_string(),
  )
  .expect("landing record is written");
}

#[tokio::test]
async fn three_level_delivery_closes_workers_and_keeps_project_open() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  let worker = h
    .create_with_task(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      "Worker",
      TaskSpec {
        goal: "Worker task.\n\n## Expected Outputs\n- (none)\n".into(),
        ..TaskSpec::default()
      },
    )
    .await;
  let worker_run_dir = h.base.store.run_dir(&worker.id, "worker-run");
  fs::create_dir_all(&worker_run_dir).unwrap();
  fs::write(worker_run_dir.join("report.md"), "Worker completed.").unwrap();
  register_run(&h.base, &worker.id, "worker-run").await;
  h.finish(&worker.id, "worker-run", RunOutcomeKind::Success).await;
  h.completion.after_run_finished(&worker.id, "worker-run").await.unwrap();
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "completed");

  let input = h.dispatcher.pending_inputs(&manager.id).unwrap();
  assert_eq!(input.len(), 1);
  let mut manager_run = new_run(&manager.id, "manager-run");
  manager_run.kind = RunKind::ManagerTurn;
  h.register_record(manager_run).await;
  let guard = h.base.store.control_lock().await;
  let claimed =
    h.dispatcher.claim_input_batch_locked(&guard, &manager.id, "manager-run", None).unwrap();
  drop(guard);
  assert_eq!(claimed.len(), 1);
  h.finish(&manager.id, "manager-run", RunOutcomeKind::Success).await;

  // Archiving the feature leaves the project open; the feature's report lands on the project with summary,
  // evidence refs, outcome archived, and its node id.
  let (status, payload) = h
    .completion
    .archive_task(
      &manager.id,
      "manager-close",
      &evidence("delegation delivered", &["run:manager-run"], &["manager-run"]),
      &CallerIdentity::Operator,
      false,
    )
    .await
    .unwrap();
  assert_eq!(status, 200);
  assert_eq!(payload, json!({"archived": [manager.id.clone()]}));
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "archived");
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "open");
  let root_events = h.base.store.load_all_facts(&root.id).unwrap();
  let reports = root_events
    .iter()
    .filter(|event| {
      event["type"] == event_types::CHILD_REPORT
        && event["child_session_id"].as_str() == Some(manager.id.as_str())
    })
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "archived");
  assert_eq!(reports[0]["summary"], "delegation delivered");
  assert_eq!(reports[0]["result_refs"].to_value(), json!(["run:manager-run"]));

  // A repeated archive writes no new facts; the archived target replays its close.
  let (status_again, payload_again) = h
    .completion
    .archive_task(
      &manager.id,
      "manager-close",
      &evidence("delegation delivered", &["run:manager-run"], &["manager-run"]),
      &CallerIdentity::Operator,
      false,
    )
    .await
    .unwrap();
  assert_eq!(status_again, 200);
  let closes = h
    .base
    .store
    .load_all_facts(&manager.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .collect::<Vec<_>>();
  assert_eq!(payload_again["closed_event_id"], closes[0]["id"].to_value());
  assert_eq!(closes.len(), 1);
}

#[tokio::test]
#[ignore = "integration"]
async fn expected_output_incident_replays_gate_automatic_close() {
  let fixture: Value =
    serde_json::from_str(include_str!("fixtures/expected_outputs_replay.json")).unwrap();
  let h = CompletionHarness::new();
  let parent = h
    .base
    .create_task("expected-output-replays", None, TaskProfile::Manager, "Replay parent")
    .await;

  for case in fixture["cases"].as_array().unwrap() {
    let name = case["name"].as_str().unwrap();
    let spec = case["task_spec"].as_str().unwrap();
    let repo_refs = spec
      .lines()
      .filter_map(|line| line.trim().strip_prefix("- ref:"))
      .map(str::trim)
      .collect::<Vec<_>>();
    let repo = (!repo_refs.is_empty()).then(|| {
      let path = h.base._home.path().join(format!("repo-{name}"));
      let remote = h.base._home.path().join(format!("remote-{name}.git"));
      fs::create_dir(&remote).unwrap();
      fs::create_dir(&path).unwrap();
      assert!(git(&remote, &["init", "--bare", "-q"]).status.success());
      assert!(git(&path, &["init", "--quiet", "-b", "main"]).status.success());
      assert!(git(&path, &["config", "user.email", "synthetic@example.test"]).status.success());
      assert!(git(&path, &["config", "user.name", "Synthetic"]).status.success());
      fs::write(path.join("result.txt"), "synthetic result\n").unwrap();
      assert!(git(&path, &["add", "."]).status.success());
      assert!(git(&path, &["commit", "--quiet", "-m", "synthetic result"]).status.success());
      assert!(git(&path, &["remote", "add", "origin", remote.to_str().unwrap()]).status.success());
      assert!(git(&path, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]).status.success());
      if case["remote_ref_present"].as_bool().unwrap() {
        for reference in &repo_refs {
          assert!(
            git(&path, &["push", "--quiet", "origin", &format!("HEAD:{reference}")])
              .status
              .success()
          );
        }
      }
      if case["remote_unavailable"].as_bool().unwrap() {
        fs::remove_dir_all(&remote).unwrap();
      }
      path
    });
    let task = h
      .create_with_task(
        &format!("expected-output-{name}"),
        Some(&parent.id),
        TaskProfile::Worker,
        name,
        TaskSpec {
          goal: spec.to_string(),
          repo_path: repo.as_ref().map(|path| path.to_string_lossy().into_owned()),
          task_type: (case["task_type"].as_str() == Some("script-run"))
            .then_some(TaskType::ScriptRun),
          ..TaskSpec::default()
        },
      )
      .await;
    let run_id = format!("run-{name}");
    let run_dir = h.base.store.run_dir(&task.id, &run_id);
    fs::create_dir_all(&run_dir).unwrap();
    // A case names its outputs under its run directory with `{RUN_DIR}`; the run's spec holds the absolute path.
    let run_dir_text = run_dir.to_string_lossy().into_owned();
    let spec = spec.replace("{RUN_DIR}", &run_dir_text);
    let task_spec_path = run_dir.join("task_spec.md");
    fs::write(&task_spec_path, spec).unwrap();
    if let Some(conclusion) = case["conclusion"].as_str() {
      fs::write(run_dir.join("report.md"), conclusion).unwrap();
    } else {
      fs::write(run_dir.join(charliebot_store::run_records::RUN_EVENTS_NAME), "").unwrap();
    }
    let mut run = new_run(&task.id, &run_id);
    run.task_spec_ref = Some(task_spec_path.to_string_lossy().into_owned());
    run.repo_path = repo.as_ref().map(|path| path.to_string_lossy().into_owned());
    h.register_record(run).await;
    h.finish(&task.id, &run_id, RunOutcomeKind::Success).await;
    h.completion.after_run_finished(&task.id, &run_id).await.unwrap();

    let report = h
      .base
      .store
      .load_all_facts(&parent.id)
      .unwrap()
      .into_iter()
      .find(|event| {
        event["type"] == event_types::CHILD_REPORT
          && event["child_session_id"].as_str() == Some(task.id.as_str())
      })
      .unwrap();
    assert_eq!(report["outcome"].to_value(), case["expected_outcome"]);
    let summary = report["summary"].to_value();
    let summary = summary.as_str().unwrap();
    assert!(
      summary.starts_with(case["expected_summary_prefix"].as_str().unwrap()),
      "{name}: {summary}"
    );
    if case["expected_outcome"] == "completed" {
      let expected_summary = format!(
        "{}\n\ncharliebot session conclusion --session {} --run {run_id}",
        case["expected_summary_prefix"].as_str().unwrap(),
        task.id
      );
      assert_eq!(summary, expected_summary, "{name}");
    }
    if let Some(expected) = case["expected_summary_contains"].as_str() {
      let expected = expected.replace("{RUN_DIR}", &run_dir_text);
      assert!(summary.contains(&expected), "{name}: {summary}");
    }
    assert!(
      summary
        .contains(&format!("charliebot session conclusion --session {} --run {run_id}", task.id))
    );
  }
}

#[tokio::test]
async fn automatic_sequence_delivery_checks_outputs_from_every_run() {
  let h = CompletionHarness::new();
  let parent = h
    .base
    .create_task("sequence-output-parent", None, TaskProfile::Manager, "Sequence parent")
    .await;
  let task = h
    .create_with_task(
      "sequence-output-child",
      Some(&parent.id),
      TaskProfile::Worker,
      "Sequence child",
      TaskSpec {
        goal: "## Goal\nRun both steps.\n\n## Expected Outputs\n- (none)\n".into(),
        ..TaskSpec::default()
      },
    )
    .await;

  for (run_id, output_spec, conclusion) in [
    (
      "first-step",
      "## Goal\nFirst step.\n\n## Expected Outputs\n- {RUN_DIR}/artifacts/result.txt\n",
      None,
    ),
    (
      "last-step",
      "## Goal\nLast step.\n\n## Expected Outputs\n- (none)\n",
      Some("Sequence completed."),
    ),
  ] {
    let run_dir = h.base.store.run_dir(&task.id, run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let task_spec_path = run_dir.join("task_spec.md");
    fs::write(&task_spec_path, output_spec.replace("{RUN_DIR}", &run_dir.to_string_lossy()))
      .unwrap();
    if let Some(conclusion) = conclusion {
      fs::write(run_dir.join("report.md"), conclusion).unwrap();
    }
    let mut run = new_run(&task.id, run_id);
    run.kind = RunKind::Iteration;
    run.task_spec_ref = Some(task_spec_path.to_string_lossy().into_owned());
    h.register_record(run).await;
    h.finish(&task.id, run_id, RunOutcomeKind::Success).await;
  }

  let complete =
    evidence("sequence completed", &["run:first-step", "run:last-step"], &["last-step"]);
  h.completion
    .evaluate_automatic_completion(
      &task.id,
      "last-step",
      None,
      None,
      Some("sequence-close"),
      Some(&complete),
    )
    .await
    .unwrap();

  let report = h
    .base
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT
        && event["child_session_id"].as_str() == Some(task.id.as_str())
    })
    .unwrap();
  assert_eq!(report["outcome"], "blocked");
  let absent = h.base.store.run_dir(&task.id, "first-step").join("artifacts/result.txt");
  assert!(
    report["summary"]
      .as_str()
      .unwrap()
      .contains(&format!("run first-step: missing expected output: {}", absent.display()))
  );
}

#[tokio::test]
async fn automatic_close_reports_legacy_task_without_expected_outputs_section() {
  let h = CompletionHarness::new();
  let parent =
    h.base.create_task("legacy-output-parent", None, TaskProfile::Manager, "Legacy parent").await;
  let task = h
    .create_with_task(
      "legacy-output-child",
      Some(&parent.id),
      TaskProfile::Worker,
      "Legacy child",
      TaskSpec { goal: "Legacy task without an output declaration.".into(), ..TaskSpec::default() },
    )
    .await;
  let run_id = "legacy-output-run";
  let run_dir = h.base.store.run_dir(&task.id, run_id);
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("report.md"), "Worker completed.\n\nExtra detail.").unwrap();
  h.register_record(new_run(&task.id, run_id)).await;
  h.finish(&task.id, run_id, RunOutcomeKind::Success).await;

  let report = h
    .base
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT
        && event["child_session_id"].as_str() == Some(task.id.as_str())
    })
    .unwrap();
  assert_eq!(report["outcome"], "completed");
  let summary = report["summary"].as_str().unwrap();
  assert!(summary.starts_with("Worker completed."), "{summary}");
  assert!(
    summary
      .contains("task spec has no ## Expected Outputs section; treated as no declared outputs")
  );
}

#[tokio::test]
async fn automatic_close_refuses_an_output_line_with_a_note_and_names_it() {
  let h = CompletionHarness::new();
  let parent =
    h.base.create_task("annotated-output-parent", None, TaskProfile::Manager, "Parent").await;
  let path = h.base._home.path().join("expected-report.md");
  fs::write(&path, "X\n").unwrap();
  let line = format!("{} (first line: X). Extra sentence.", path.to_str().unwrap());
  let goal = format!("Task\n\n## Expected Outputs\n- {line}\n");
  assert!(charliebot_tasks::expected_outputs::validate(&goal, None).is_err());
  let task = h
    .create_with_task(
      "annotated-output-child",
      Some(&parent.id),
      TaskProfile::Worker,
      "Annotated output child",
      TaskSpec { goal, ..TaskSpec::default() },
    )
    .await;
  let run_id = "annotated-output-run";
  let run_dir = h.base.store.run_dir(&task.id, run_id);
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("report.md"), "Worker completed.").unwrap();
  h.register_record(new_run(&task.id, run_id)).await;
  h.finish(&task.id, run_id, RunOutcomeKind::Success).await;

  let report = h
    .base
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT
        && event["child_session_id"].as_str() == Some(task.id.as_str())
    })
    .unwrap();
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().unwrap();
  assert!(
    summary.contains(&format!("expected output '{line}' is not an accepted form")),
    "{summary}"
  );
}

#[tokio::test]
async fn operator_archive_of_child_delivers_one_deferred_report_without_waking_parent() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  let descendant =
    h.base.create_task("descendant", Some(&child.id), TaskProfile::Worker, "Descendant").await;
  let wakes = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&wakes)))));

  let archived = h
    .completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();

  assert_eq!(archived, [child.id.clone(), descendant.id.clone()]);
  let child_close = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(child_close["report_to"], root.id);
  let descendant_close = h
    .base
    .store
    .load_all_facts(&descendant.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(descendant_close["report_to"].to_value(), Value::Null);
  assert_eq!(descendant_close["archived_with"], child.id);
  let reports = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["child_session_id"], child.id);
  assert_eq!(reports[0]["child_event_id"], child_close["id"]);
  assert_eq!(reports[0]["outcome"], "archived");
  assert_eq!(reports[0]["summary"], "archived by the user");
  assert_eq!(
    reports[0][event_types::NO_WAKE].to_value(),
    json!(true),
    "the operator's report waits for the parent's next turn"
  );
  assert_eq!(wakes.load(Ordering::SeqCst), 0, "the operator's archive starts no parent turn");
  assert!(
    h.dispatcher.pending_inputs(&root.id).unwrap().is_empty(),
    "the deferred report asks for no turn"
  );
  assert_eq!(
    h.dispatcher.all_pending_inputs(&root.id).unwrap().len(),
    1,
    "the report stays in the parent's inputs"
  );
}

#[tokio::test]
async fn agent_archive_defers_its_report_only_when_the_recipient_archived() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  let mid = h.base.create_task("mid", Some(&root.id), TaskProfile::Manager, "Mid").await;
  let leaf = h.base.create_task("leaf", Some(&mid.id), TaskProfile::Manager, "Leaf").await;
  let wakes = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&wakes)))));
  let by_root = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
  let report_to = |parent_id: &str| {
    h.base
      .store
      .load_all_facts(parent_id)
      .unwrap()
      .into_iter()
      .find(|event| event["type"] == event_types::CHILD_REPORT)
      .unwrap()
  };

  h.completion
    .archive_subtree(&child.id, Some("archive-child"), "done", &[], &[], &by_root)
    .await
    .unwrap();
  let own = report_to(&root.id);
  assert_eq!(own["outcome"], "archived");
  assert_eq!(own[event_types::NO_WAKE].to_value(), json!(true));
  assert_eq!(wakes.load(Ordering::SeqCst), 0, "the parent's own archive starts no turn");
  assert!(h.dispatcher.pending_inputs(&root.id).unwrap().is_empty());

  h.completion
    .archive_subtree(&leaf.id, Some("archive-leaf"), "done", &[], &[], &by_root)
    .await
    .unwrap();
  assert_eq!(report_to(&mid.id)[event_types::NO_WAKE].to_value(), Value::Null);
  assert_eq!(wakes.load(Ordering::SeqCst), 1, "another agent's archive wakes the parent once");
}

/// Fails its first `failures` launches, then answers as a launch that started nothing.
struct FlakyExecutor {
  calls: AtomicUsize,
  failures: usize,
}

impl DispatchExecutor for FlakyExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    let call = self.calls.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move {
      if call < self.failures {
        return Err(charliebot_store::StoreError::new("synthetic launch failure"));
      }
      Ok(None)
    })
  }
}

#[tokio::test]
async fn a_failed_parent_wake_is_tried_again_until_it_succeeds_or_the_server_stops() {
  for (failures, expected_calls) in [(1, 2), (usize::MAX, 11)] {
    let h = CompletionHarness::new();
    let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
    let mid = h.base.create_task("mid", Some(&root.id), TaskProfile::Manager, "Mid").await;
    let leaf = h.base.create_task("leaf", Some(&mid.id), TaskProfile::Manager, "Leaf").await;
    let executor = Arc::new(FlakyExecutor { calls: AtomicUsize::new(0), failures });
    h.dispatcher.set_executor(Some(executor.clone()));
    tokio::time::pause();
    let by_root = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
    h.completion
      .archive_subtree(&leaf.id, Some("archive-leaf"), "done", &[], &[], &by_root)
      .await
      .unwrap();

    // Ten retry periods after the first try.
    tokio::time::sleep(std::time::Duration::from_secs(10 * 60 + 30)).await;
    assert_eq!(executor.calls.load(Ordering::SeqCst), expected_calls);
    assert_eq!(h.dispatcher.pending_inputs(&mid.id).unwrap().len(), 1);

    h.features.services.startup_stop.cancel();
    tokio::time::sleep(std::time::Duration::from_secs(10 * 60)).await;
    assert_eq!(executor.calls.load(Ordering::SeqCst), expected_calls);
    tokio::time::resume();
  }
}

/// Cancel a manager child and a worker child of one root as `caller_of(root)`, and check that both reports wait for
/// the root's next turn.
async fn assert_cancels_of_children_defer_their_reports(
  caller_of: impl Fn(&str) -> CallerIdentity,
) {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager child").await;
  let worker =
    h.base.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker child").await;
  let wakes = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&wakes)))));

  let caller = caller_of(&root.id);
  h.completion.cancel_task(&manager.id, "cancel-manager-child", "stop", &caller).await.unwrap();
  h.completion.cancel_task(&worker.id, "cancel-worker-child", "stop", &caller).await.unwrap();

  let reports: Vec<Value> = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .collect();
  assert_eq!(reports.len(), 2, "each cancelled child reports once");
  for report in &reports {
    assert_eq!(report["outcome"], "cancelled");
    assert_eq!(
      report[event_types::NO_WAKE],
      json!(true),
      "the cancel report waits for the next turn"
    );
  }
  assert_eq!(wakes.load(Ordering::SeqCst), 0, "the cancels start no parent turn");
  assert!(h.dispatcher.pending_inputs(&root.id).unwrap().is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn operator_cancel_of_children_defers_their_reports_for_a_manager_and_a_worker() {
  assert_cancels_of_children_defer_their_reports(|_| CallerIdentity::Operator).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn agent_cancel_of_its_own_children_defers_their_reports() {
  assert_cancels_of_children_defer_their_reports(|root_id| agent(root_id, "root-run")).await;
}

#[tokio::test]
async fn archived_parent_keeps_child_archive_report_as_history_without_waking() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  let root_close = control_events::archived_close_event(
    &root.id,
    "archive-root",
    "archived by the user",
    None,
    None,
    None,
    ACTOR_USER,
    &[],
    &[],
  );
  let guard = h.base.store.control_lock().await;
  h.base.store.append_control_fact(&guard, &root.id, root_close).await.unwrap();
  drop(guard);
  h.base.store.invalidate_tree_index();
  let wakes = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&wakes)))));

  h.completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();

  let reports = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "archived");
  let child_close_id = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap()["id"]
    .as_str()
    .expect("the close fact id is a string")
    .to_string();
  assert!(
    h.base
      .store
      .facts_of(&root.id)
      .unwrap()
      .delivered_reports
      .contains(&(child.id.clone(), child_close_id))
  );
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "archived");
  assert!(h.dispatcher.pending_inputs(&root.id).unwrap().is_empty());
  assert_eq!(wakes.load(Ordering::SeqCst), 0, "an archived parent wakes nobody");
  assert!(
    h.base
      .store
      .load_all_facts(&root.id)
      .unwrap()
      .iter()
      .all(|event| event["type"] != event_types::TASK_REOPENED)
  );
}

#[tokio::test]
async fn preexisting_close_request_closes_as_archived_and_reports_to_parent() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "run-manager", RunKind::ManagerTurn)).await;
  let request_id = "saved-before-archive-route";
  let request = control_events::build_control_event(
    event_types::TASK_CLOSE_REQUESTED,
    ACTOR_SYSTEM,
    &manager.id,
    Some(&control_events::stable_close_request_event_id(&manager.id, request_id)),
    None,
    [
      ("request_id".to_string(), json!(request_id)),
      ("owner_run_id".to_string(), json!("run-manager")),
      ("summary".to_string(), json!("finished the task")),
      ("result_refs".to_string(), json!(["report:finished"])),
      ("run_ids".to_string(), json!([])),
    ],
  );
  let guard = h.base.store.control_lock().await;
  h.base.store.append_control_fact(&guard, &manager.id, request).await.unwrap();
  drop(guard);
  h.base.store.invalidate_tree_index();

  h.finish(&manager.id, "run-manager", RunOutcomeKind::Success).await;

  let closes = h
    .base
    .store
    .load_all_facts(&manager.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .collect::<Vec<_>>();
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "archived");
  assert_eq!(closes[0]["report_to"], root.id);
  let reports = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "archived");
}

#[tokio::test]
#[ignore = "integration"]
async fn implement_completion_requires_review_and_landing_evidence() {
  let h = CompletionHarness::new();
  let temp = tempfile::tempdir().unwrap();
  let repo = temp.path().join("repo");
  let commit = synthetic_git_repo(&repo);
  let task = h
    .create_with_task(
      "implement",
      None,
      TaskProfile::Worker,
      "Implement",
      TaskSpec {
        goal: task_spec_markdown("synthetic implementation"),
        repo_path: Some(repo.to_string_lossy().into_owned()),
        base_branch: Some("main".into()),
        task_type: Some(TaskType::Implement),
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      },
    )
    .await;
  let mut work = new_run(&task.id, "work-run");
  work.repo_path = Some(repo.to_string_lossy().into_owned());
  work.base_branch = Some("main".into());
  h.register_record(work).await;
  let work_dir = h.base.store.run_dir(&task.id, "work-run");
  fs::create_dir_all(&work_dir).unwrap();
  fs::write(work_dir.join("report.md"), "Synthetic implementation completed.").unwrap();
  h.finish(&task.id, "work-run", RunOutcomeKind::Success).await;

  let meta = h.base.store.load_task_meta(&task.id).await.unwrap();
  let blockers = h
    .completion
    .verified_evidence_blockers(
      &meta,
      &evidence("implementation", &["run:work-run"], &["work-run"]),
      None,
    )
    .await
    .unwrap();
  assert!(
    blockers
      .contains(&"implement completion requires a successful review run of this task".to_string())
  );
  assert!(
    blockers.contains(&"implement completion requires target-branch landing evidence".to_string())
  );

  let mut review = new_run(&task.id, "review-run");
  review.kind = RunKind::Review;
  review.review_of_run_id = Some("work-run".into());
  review.base_branch = Some("main".into());
  h.register_record(review).await;
  h.finish(&task.id, "review-run", RunOutcomeKind::Success).await;
  write_landing_record(&h, &task.id, "landed", "main", &commit);
  let landed_ref = format!("landed:main@{commit}");
  let mut complete = evidence("implementation", &["run:work-run", &landed_ref], &["work-run"]);
  complete.review_run_ids = vec!["review-run".into()];
  assert_eq!(
    h.completion
      .evaluate_automatic_completion(
        &task.id,
        "work-run",
        None,
        None,
        Some("valid-implement"),
        Some(&complete)
      )
      .await
      .unwrap()
      .0,
    200
  );
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "completed");
}

#[tokio::test]
#[ignore = "integration"]
async fn the_close_report_names_the_saved_patch_or_the_kept_working_copy() {
  let h = CompletionHarness::new();
  let temp = tempfile::tempdir().unwrap();
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  for case in ["edited", "nested", "clean"] {
    let copy = temp.path().join(case);
    synthetic_git_repo(&copy);
    match case {
      "edited" => fs::write(copy.join("result.txt"), "uncommitted edit\n").unwrap(),
      "nested" => {
        synthetic_git_repo(&copy.join("clone"));
      }
      _ => {}
    }
    let spec = TaskSpec {
      goal: task_spec_markdown("synthetic edit"),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: None,
      needs_images: false,
      force_push_branch: None,
    };
    let task = h.create_with_task(case, Some(&manager.id), TaskProfile::Worker, case, spec).await;
    let mut work = new_run(&task.id, "work-run");
    work.repo_path = Some(copy.to_string_lossy().into_owned());
    work.worktree_path = work.repo_path.clone();
    h.register_record(work).await;
    let work_dir = h.base.store.run_dir(&task.id, "work-run");
    fs::create_dir_all(&work_dir).unwrap();
    fs::write(work_dir.join("report.md"), "Synthetic work completed.").unwrap();
    h.finish(&task.id, "work-run", RunOutcomeKind::Success).await;
    h.completion
      .evaluate_automatic_completion(&task.id, "work-run", None, None, None, None)
      .await
      .unwrap();

    let report = h
      .base
      .store
      .load_all_facts(&manager.id)
      .unwrap()
      .into_iter()
      .find(|event| {
        event["type"] == event_types::CHILD_REPORT && event["child_session_id"] == task.id.as_str()
      })
      .unwrap();
    let summary = report["summary"].as_str().unwrap();
    let patch = h.base.store.run_dir(&task.id, "work-run").join("worktree_archive/tracked.patch");
    let names_patch = summary.contains(&patch.display().to_string());
    let names_copy = summary.contains(&format!("not removed: {}", copy.display()));
    assert_eq!(
      (names_patch, names_copy),
      (case == "edited", case == "nested"),
      "{case}: {summary}"
    );
    assert_eq!(patch.is_file(), case == "edited", "{case}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_automatic_close_with_noop_landing_ref_stays_open() {
  let h = CompletionHarness::new();
  let temp = tempfile::tempdir().unwrap();
  let repo = temp.path().join("repo");
  let unchanged_base = synthetic_git_repo(&repo);

  let task = h
    .create_with_task(
      "forged-landing",
      None,
      TaskProfile::Worker,
      "Implement",
      TaskSpec {
        goal: task_spec_markdown("synthetic implementation"),
        repo_path: Some(repo.to_string_lossy().into_owned()),
        base_branch: Some("main".into()),
        task_type: Some(TaskType::Implement),
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      },
    )
    .await;
  let mut work = new_run(&task.id, "work-run");
  work.repo_path = Some(repo.to_string_lossy().into_owned());
  work.base_branch = Some("main".into());
  h.register_record(work).await;
  let work_dir = h.base.store.run_dir(&task.id, "work-run");
  fs::create_dir_all(&work_dir).unwrap();
  fs::write(work_dir.join("report.md"), "Synthetic implementation completed.").unwrap();
  h.finish(&task.id, "work-run", RunOutcomeKind::Success).await;
  let mut review = new_run(&task.id, "review-run");
  review.kind = RunKind::Review;
  review.review_of_run_id = Some("work-run".into());
  review.repo_path = Some(repo.to_string_lossy().into_owned());
  review.base_branch = Some("main".into());
  h.register_record(review).await;
  h.finish(&task.id, "review-run", RunOutcomeKind::Success).await;

  let mut completion = evidence(
    "no-op landing",
    &["run:work-run", &format!("landed:main@{unchanged_base}")],
    &["work-run"],
  );
  completion.review_run_ids = vec!["review-run".into()];
  let result = h
    .completion
    .evaluate_automatic_completion(
      &task.id,
      "work-run",
      None,
      None,
      Some("forged-auto"),
      Some(&completion),
    )
    .await;
  assert!(
    matches!(result, Err(StoreError::Conflict(blockers)) if blockers.iter().any(|b| b.contains("the task has no landing record")))
  );
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "open");
}

#[tokio::test]
#[ignore = "integration"]
async fn branch_delivery_accepts_its_approved_record_while_the_base_stays_unchanged() {
  let h = CompletionHarness::new();
  let temp = tempfile::tempdir().unwrap();
  let repo = temp.path().join("repo");
  let base_sha = synthetic_git_repo(&repo);
  assert!(git(&repo, &["switch", "-q", "-c", "task/approved"]).status.success());
  fs::write(repo.join("branch-only.txt"), "approved task branch\n").unwrap();
  assert!(git(&repo, &["add", "-A"]).status.success());
  assert!(git(&repo, &["commit", "-q", "-m", "approved task branch"]).status.success());
  let branch_sha =
    String::from_utf8(git(&repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_string();
  let origin = temp.path().join("origin.git");
  let cloned =
    Command::new("git").args(["clone", "--bare"]).arg(&repo).arg(&origin).output().unwrap();
  assert!(
    cloned.status.success(),
    "git clone --bare failed: {}",
    String::from_utf8_lossy(&cloned.stderr)
  );
  assert!(git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]).status.success());

  let task = h
    .create_with_task(
      "branch-delivery",
      None,
      TaskProfile::Worker,
      "Branch delivery",
      TaskSpec {
        goal: format!(
          "{}\n\n## Delivery\n- branch\n",
          task_spec_markdown("synthetic implementation")
        ),
        repo_path: Some(repo.to_string_lossy().into_owned()),
        base_branch: Some("main".into()),
        task_type: Some(TaskType::Implement),
        ..TaskSpec::default()
      },
    )
    .await;
  let mut work = new_run(&task.id, "work-run");
  work.repo_path = Some(repo.to_string_lossy().into_owned());
  work.base_branch = Some("main".into());
  work.branch_name = Some("task/approved".into());
  h.register_record(work).await;
  h.finish(&task.id, "work-run", RunOutcomeKind::Success).await;
  let mut review = new_run(&task.id, "review-run");
  review.kind = RunKind::Review;
  review.review_of_run_id = Some("work-run".into());
  h.register_record(review).await;
  h.finish(&task.id, "review-run", RunOutcomeKind::Success).await;
  write_landing_record(&h, &task.id, "approved-not-landed", "main", &branch_sha);

  let approved_ref = format!("approved:origin/task/approved@{branch_sha}");
  let mut approved = evidence("branch delivered", &["run:work-run", &approved_ref], &["work-run"]);
  approved.review_run_ids = vec!["review-run".into()];
  approved.landing = Some(LandingEvidence {
    branch: "origin/task/approved".into(),
    commit: branch_sha,
    repo_path: Some(repo.to_string_lossy().into_owned()),
  });
  let meta = h.base.store.load_task_meta(&task.id).await.unwrap();
  let blockers = h.completion.verified_evidence_blockers(&meta, &approved, None).await.unwrap();
  assert!(blockers.is_empty(), "a branch delivery's approval record verifies: {blockers:?}");
  assert_eq!(
    String::from_utf8(git(&repo, &["rev-parse", "main"]).stdout).unwrap().trim(),
    base_sha
  );
}

#[tokio::test]
async fn own_run_request_naming_a_foreign_run_is_refused_and_not_saved() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let foreign = h.base.create_task("foreign", None, TaskProfile::Worker, "Foreign").await;
  h.register_record(live_run(&task.id, "owner-run", RunKind::ManagerTurn)).await;
  register_run(&h.base, &foreign.id, "foreign-run").await;
  h.finish(&foreign.id, "foreign-run", RunOutcomeKind::Success).await;

  let result = h
    .completion
    .archive_task(
      &task.id,
      "foreign-evidence",
      &evidence("manager done", &["run:foreign-run"], &["foreign-run"]),
      &agent(&task.id, "owner-run"),
      false,
    )
    .await;
  assert!(
    matches!(result, Err(StoreError::Conflict(blockers)) if blockers.iter().any(|b| b == &format!("run foreign-run is not a Run of task {} or its children", task.id)))
  );
  assert!(h.base.store.facts_of(&task.id).unwrap().close_requests.is_empty());
}

#[tokio::test]
async fn own_run_request_with_an_open_child_is_refused_and_not_saved() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let child = h.base.create_task("child", Some(&task.id), TaskProfile::Worker, "Child").await;
  h.register_record(live_run(&task.id, "owner-run", RunKind::ManagerTurn)).await;
  let result = h
    .completion
    .archive_task(
      &task.id,
      "open-child",
      &evidence("manager done", &["report:child"], &["owner-run"]),
      &agent(&task.id, "owner-run"),
      false,
    )
    .await;
  assert!(
    matches!(result, Err(StoreError::Conflict(blockers)) if blockers.contains(&format!("has open descendant task {}", child.id)))
  );
  assert!(h.base.store.facts_of(&task.id).unwrap().close_requests.is_empty());
}

#[tokio::test]
async fn saved_request_blocked_after_its_run_wakes_the_requester_once() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&task.id, "owner-run", RunKind::ManagerTurn)).await;
  let own = agent(&task.id, "owner-run");
  assert_eq!(
    h.completion
      .archive_task(
        &task.id,
        "close-after-finish",
        &evidence("manager done", &["run:owner-run"], &["owner-run"]),
        &own,
        false,
      )
      .await
      .unwrap()
      .0,
    202
  );
  let child =
    h.base.create_task("late-child", Some(&task.id), TaskProfile::Worker, "Late child").await;
  h.finish(&task.id, "owner-run", RunOutcomeKind::Success).await;

  let notice_id = control_events::stable_close_blocked_notice_id(&task.id, "close-after-finish");
  let notices = h
    .base
    .store
    .load_all_facts(&task.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::SCHEDULED_TRIGGER && event["id"] == notice_id)
    .count();
  assert_eq!(notices, 1);
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&child.id).unwrap(), "open");
}

#[tokio::test]
#[ignore = "integration"]
async fn agent_cancels_only_its_own_direct_child() {
  let h = CompletionHarness::new();
  let parent = h.base.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = h.base.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  let unrelated = h.base.create_task("unrelated", None, TaskProfile::Worker, "Unrelated").await;

  let closed = h
    .completion
    .cancel_task(&child.id, "agent-cancel", "obsolete", &agent(&parent.id, "parent-run"))
    .await;
  assert_eq!(closed.unwrap()["session_id"], child.id);
  let denied = h
    .completion
    .cancel_task(&unrelated.id, "agent-cancel-2", "outside scope", &agent(&parent.id, "parent-run"))
    .await;
  assert!(
    matches!(denied, Err(StoreError::Forbidden(message)) if message == "an agent may only cancel a direct child of its own task")
  );
  assert_eq!(h.base.store.task_state(&unrelated.id).unwrap(), "open");
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_cancel_stops_queued_runs_and_keeps_manager_and_sequence_blockers() {
  // The cgroup tests redirect the process-wide cgroup base and list a fake cgroup under this worker's id ("worker"
  // under "manager"). The lock keeps that redirect from reaching this cancel, so its count is the worker's own.
  let _base_lock = CGROUP_BASE_TEST_LOCK.lock().await;
  let h = CompletionHarness::new();
  let caller = CallerIdentity::Operator;
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "manager-run", RunKind::ManagerTurn)).await;
  let manager_result =
    h.completion.cancel_task(&manager.id, "cancel-manager", "stop", &caller).await;
  assert!(matches!(manager_result, Err(StoreError::Conflict(_))));
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");

  let sequence =
    h.base.create_task("sequence", Some(&manager.id), TaskProfile::Worker, "Sequence").await;
  let mut sequence_run = new_run(&sequence.id, "sequence-run");
  sequence_run.sequence_ref = Some(charliebot_store::run_records::SequenceRef {
    kind: "improve".to_string(),
    owner_ref: "improve:synthetic".to_string(),
    position: 0,
  });
  h.register_record(sequence_run).await;
  let sequence_events = h.base.store.load_all_facts(&sequence.id).unwrap();
  let sequence_result =
    h.completion.cancel_task(&sequence.id, "cancel-sequence", "stop", &caller).await;
  assert!(matches!(sequence_result, Err(StoreError::Conflict(_))));
  assert_eq!(h.base.store.load_all_facts(&sequence.id).unwrap(), sequence_events);

  let worker = h.base.create_task("worker", Some(&manager.id), TaskProfile::Worker, "Worker").await;
  register_run(&h.base, &worker.id, "queued-run").await;
  let result = h.completion.cancel_task(&worker.id, "cancel-worker", "stop", &caller).await;
  assert!(result.is_ok(), "cancelling a worker should stop its queued run");
  let result = result.unwrap();
  assert_eq!(result["stopped_runs"], json!([{"run_id":"queued-run","outcome":"never_launched"}]));
  assert_eq!(
    result["stopped_processes"],
    json!(0),
    "a worker without a session cgroup stops no process"
  );
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "cancelled");
  let replay =
    h.completion.cancel_task(&worker.id, "cancel-worker", "changed", &caller).await.unwrap();
  assert_eq!(replay, result);
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_cancel_reports_a_failed_trigger_cancel_beside_the_close() {
  // A cancel ends the session cgroup of the worker on the real base, which the cgroup tests redirect: the lock keeps
  // their redirect from reaching this cancel, so its answer lists only the trigger failure.
  let _base_lock = CGROUP_BASE_TEST_LOCK.lock().await;
  let h = CompletionHarness::with_pending_triggers(Arc::new(FailingPendingTriggers));
  let caller = CallerIdentity::Operator;
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let worker = h.base.create_task("worker", Some(&manager.id), TaskProfile::Worker, "Worker").await;
  let result = h
    .completion
    .cancel_task(&worker.id, "cancel-worker", "stop", &caller)
    .await
    .expect("the close is recorded, so the cancel answers with its failure");
  assert_eq!(result["failures"], json!(["synthetic trigger store refused the cancel"]));
  assert_eq!(result["cancelled_triggers"], json!([]));
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "cancelled");
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_by_the_manager_parent_records_close_and_child_report() {
  let h = CompletionHarness::new();
  let parent = h.base.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = h.base.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  h.completion
    .cancel_task(&child.id, "agent-cancel", "obsolete delegation", &agent(&parent.id, "parent-run"))
    .await
    .unwrap();
  let close = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(close["actor"], ACTOR_AGENT);
  let report = h
    .base
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT && event["child_event_id"] == close["id"]
    })
    .unwrap();
  assert_eq!(report["outcome"], "cancelled");
}

#[tokio::test]
async fn manager_archive_of_a_subtree_task_archives_it_and_reports_to_its_parent() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  let target =
    h.base.create_task("target", Some(&manager.id), TaskProfile::Manager, "Target").await;
  let grandchild =
    h.base.create_task("grandchild", Some(&target.id), TaskProfile::Worker, "Grandchild").await;

  let (status, payload) = h
    .completion
    .archive_task(
      &target.id,
      "agent-subtree",
      &evidence("line cleanup", &[], &[]),
      &agent(&manager.id, "manager-run"),
      false,
    )
    .await
    .unwrap();
  assert_eq!(status, 200);
  assert_eq!(payload, json!({"archived": [target.id.clone(), grandchild.id.clone()]}));
  assert_eq!(h.base.store.task_state(&target.id).unwrap(), "archived");
  assert_eq!(h.base.store.task_state(&grandchild.id).unwrap(), "archived");
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");

  // The target's close fact names the caller in archived_by and reports to the target's parent.
  let close = h
    .base
    .store
    .load_all_facts(&target.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(close["actor"], ACTOR_AGENT);
  assert_eq!(close["archived_by"], manager.id);
  assert_eq!(close["summary"], "line cleanup");
  assert_eq!(close["report_to"], manager.id);
  let report = h
    .base
    .store
    .load_all_facts(&manager.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT && event["child_event_id"] == close["id"]
    })
    .unwrap();
  assert_eq!(report["outcome"], "archived");
}

#[tokio::test]
async fn manager_archive_of_another_task_needs_the_subtree_or_the_non_child_confirmation() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  let worker = h.base.create_task("worker", Some(&manager.id), TaskProfile::Worker, "Worker").await;
  let outside = h.base.create_task("outside", None, TaskProfile::Manager, "Outside").await;
  let caller = agent(&manager.id, "manager-run");

  // A worker caller may not archive any other task, with or without the confirmation.
  let worker_refusal = h
    .completion
    .archive_task(
      &root.id,
      "worker-archive",
      &evidence("", &[], &[]),
      &agent(&worker.id, "worker-run"),
      true,
    )
    .await;
  assert!(
    matches!(worker_refusal, Err(StoreError::Forbidden(message)) if message == "only a manager can archive another task")
  );

  // A manager refuses a task outside its subtree without the confirmation and changes nothing.
  let outside_refusal = h
    .completion
    .archive_task(&outside.id, "outside-archive", &evidence("", &[], &[]), &caller, false)
    .await;
  assert!(
    matches!(outside_refusal, Err(StoreError::Forbidden(ref message)) if message.contains("--archive-non-child")),
    "{outside_refusal:?}"
  );
  assert_eq!(h.base.store.task_state(&outside.id).unwrap(), "open");
  assert!(
    !h.base
      .store
      .load_all_facts(&outside.id)
      .unwrap()
      .iter()
      .any(|event| event["type"] == event_types::TASK_CLOSED)
  );

  // With the confirmation the archive lands; the close fact names the caller and defaults the summary to it.
  let (status, payload) = h
    .completion
    .archive_task(&outside.id, "outside-archive", &evidence("", &[], &[]), &caller, true)
    .await
    .unwrap();
  assert_eq!(status, 200);
  assert_eq!(payload, json!({"archived": [outside.id.clone()]}));
  let close = h
    .base
    .store
    .load_all_facts(&outside.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(close["actor"], ACTOR_AGENT);
  assert_eq!(close["archived_by"], manager.id);
  assert_eq!(close["summary"], format!("archived by {}", manager.id));
}

#[tokio::test]
async fn agent_archive_of_a_subtree_with_an_unfinished_run_refuses_like_the_operator() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  let target = h.base.create_task("target", Some(&manager.id), TaskProfile::Worker, "Target").await;
  register_run(&h.base, &target.id, "queued-run").await;

  let agent_refusal = h
    .completion
    .archive_task(
      &target.id,
      "agent-blocked",
      &evidence("", &[], &[]),
      &agent(&manager.id, "manager-run"),
      false,
    )
    .await;
  let operator_refusal = h
    .completion
    .archive_subtree(
      &target.id,
      Some("operator-blocked"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await;
  let (agent_refusal, operator_refusal) =
    (agent_refusal.unwrap_err(), operator_refusal.unwrap_err());
  assert_eq!(agent_refusal.status_code(), Some(409));
  assert!(!agent_refusal.blockers().unwrap().is_empty());
  assert_eq!(agent_refusal.blockers(), operator_refusal.blockers());
  assert_eq!(h.base.store.task_state(&target.id).unwrap(), "open");
}

#[tokio::test]
async fn own_run_archive_closes_without_takeoff_after_no_earlier_run() {
  assert_own_run_archive(None).await;
}

#[tokio::test]
async fn own_run_archive_closes_without_takeoff_after_earlier_success() {
  assert_own_run_archive(Some(RunOutcomeKind::Success)).await;
}

#[tokio::test]
async fn own_run_archive_closes_without_takeoff_after_earlier_failure() {
  assert_own_run_archive(Some(RunOutcomeKind::Failed)).await;
}

async fn assert_own_run_archive(previous_outcome: Option<RunOutcomeKind>) {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  let blocked_manager =
    h.base.create_task("blocked-manager", Some(&root.id), TaskProfile::Manager, "Blocked").await;
  h.register_record(live_run(&blocked_manager.id, "blocked-owner-run", RunKind::ManagerTurn)).await;
  h.base
    .create_task("open-child", Some(&blocked_manager.id), TaskProfile::Worker, "Open child")
    .await;
  if let Some(outcome) = previous_outcome {
    h.register_record(live_run(&child.id, "previous-turn", RunKind::ManagerTurn)).await;
    h.finish(&child.id, "previous-turn", outcome).await;
  }
  h.register_record(live_run(&child.id, "child-owner-run", RunKind::ManagerTurn)).await;

  // An agent may not archive a task outside its subtree without the non-child confirmation.
  let outside_subtree = h
    .completion
    .archive_task(
      &root.id,
      "wrong-task",
      &evidence("coordination complete", &["report:feature-coordinated"], &[]),
      &agent(&child.id, "child-owner-run"),
      false,
    )
    .await;
  assert!(
    matches!(outside_subtree, Err(StoreError::Forbidden(message)) if message.contains("--archive-non-child"))
  );

  // An open descendant refuses the request before it is saved.
  let blocked = h
    .completion
    .archive_task(
      &blocked_manager.id,
      "blocked-by-child",
      &evidence("manager report", &["report:manager-report"], &[]),
      &agent(&blocked_manager.id, "blocked-owner-run"),
      false,
    )
    .await;
  assert!(
    matches!(blocked, Err(StoreError::Conflict(blockers)) if blockers.iter().any(|b| b.contains("open descendant")))
  );
  assert_eq!(
    h.base
      .store
      .load_all_facts(&blocked_manager.id)
      .unwrap()
      .iter()
      .filter(|event| event["type"] == event_types::TASK_CLOSE_REQUESTED)
      .count(),
    0
  );

  // The owner's own active Run may archive its task with no run_ids evidence at all.
  let pending = h
    .completion
    .archive_task(
      &child.id,
      "close-1",
      &evidence("coordination complete", &["report:feature-coordinated"], &[]),
      &agent(&child.id, "child-owner-run"),
      false,
    )
    .await
    .unwrap();
  assert_eq!(pending.0, 202);
  assert_eq!(pending.1["status"], "pending_run_finish");
  assert_eq!(h.base.store.task_state(&child.id).unwrap(), "open");

  // The owner Run finishes successfully: the archive lands and reports to the parent.
  h.finish(&child.id, "child-owner-run", RunOutcomeKind::Success).await;
  assert_eq!(h.base.store.task_state(&child.id).unwrap(), "archived");
  let closes = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .collect::<Vec<_>>();
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "archived");
  assert_eq!(closes[0]["report_to"], root.id);
  let reports = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "archived");

  // The ancestor holds its own conditions: it stays open after the child archived.
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "open");
}

#[tokio::test]
async fn agent_manager_child_creation_replays_without_takeoff() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let caller = TaskCaller::Agent { session_id: root.id.clone() };
  let request = create_request("child-manager", Some(&root.id), TaskProfile::Manager, None);
  let child = h.base.store.create_task(request.clone(), caller.clone(), Map::new()).await.unwrap();
  let replay = h.base.store.create_task(request, caller, Map::new()).await.unwrap();
  assert_eq!(child.id, replay.id);
  assert_eq!(child.profile, TaskProfile::Manager);
  let created = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::TASK_CREATED)
    .collect::<Vec<_>>();
  assert_eq!(created.len(), 1);
  assert_eq!(created[0]["actor"], ACTOR_AGENT);
  assert!(
    h.base
      .store
      .load_all_facts(&root.id)
      .unwrap()
      .iter()
      .all(|event| event["type"] != event_types::USER)
  );
}

#[tokio::test]
async fn open_manager_chain_creates_workers_without_user_input_at_any_depth() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h
    .base
    .store
    .create_task(
      create_request("child-manager", Some(&root.id), TaskProfile::Manager, None),
      TaskCaller::Agent { session_id: root.id.clone() },
      Map::new(),
    )
    .await
    .unwrap();
  let grandchild = h
    .base
    .store
    .create_task(
      create_request("grandchild-manager", Some(&child.id), TaskProfile::Manager, None),
      TaskCaller::Agent { session_id: child.id.clone() },
      Map::new(),
    )
    .await
    .unwrap();
  h.dispatcher
    .admit_input(
      &grandchild.id,
      event_types::AGENT_MESSAGE,
      "implement without user message",
      ACTOR_AGENT,
      json!({"from_session": child.id}),
    )
    .await
    .unwrap();
  let worker_request = create_request(
    "implementation",
    Some(&grandchild.id),
    TaskProfile::Worker,
    Some(TaskSpec {
      goal: task_spec_markdown("synthetic implementation"),
      repo_path: None,
      base_branch: None,
      task_type: Some(TaskType::Implement),
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: None,
      needs_images: false,
      force_push_branch: None,
    }),
  );
  let worker = h
    .base
    .store
    .create_task(
      worker_request,
      TaskCaller::Agent { session_id: grandchild.id.clone() },
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(worker.profile, TaskProfile::Worker);
  for session_id in [&root.id, &child.id, &grandchild.id] {
    assert!(
      h.base
        .store
        .load_all_facts(session_id)
        .unwrap()
        .iter()
        .all(|event| event["type"] != event_types::USER)
    );
  }
}

#[tokio::test]
async fn queued_retry_under_a_closed_root_is_refused_and_names_the_root() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = h
    .base
    .store
    .create_task(
      create_request(
        "implementation",
        Some(&root.id),
        TaskProfile::Worker,
        Some(TaskSpec {
          goal: task_spec_markdown("synthetic implementation"),
          repo_path: None,
          base_branch: None,
          task_type: Some(TaskType::Implement),
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
      ),
      TaskCaller::Agent { session_id: root.id.clone() },
      Map::new(),
    )
    .await
    .unwrap();
  h.dispatcher
    .admit_input(
      &worker.id,
      event_types::AGENT_MESSAGE,
      "implement the feature",
      ACTOR_AGENT,
      json!({"from_session": root.id}),
    )
    .await
    .unwrap();
  let mut original = new_run(&worker.id, "work-run");
  original.kind = RunKind::Work;
  original.backend = Some("synthetic".into());
  original.model = Some("synthetic-model".into());
  h.register_record(original).await;
  h.finish(&worker.id, "work-run", RunOutcomeKind::Failed).await;
  let cfg = h.features.config.get().unwrap();
  let retry = charliebot_tasks::task_sessions::create_retry(
    &h.features.store,
    &cfg,
    &worker.id,
    "retry-1",
    "work-run",
    None,
    None,
  )
  .await
  .unwrap();

  let guard = h.base.store.control_lock().await;
  let close_root = control_events::build_control_event(
    "task_closed",
    ACTOR_SYSTEM,
    &root.id,
    None,
    None,
    [("outcome".to_string(), json!("completed"))],
  );
  h.base.store.append_control_fact(&guard, &root.id, close_root).await.unwrap();
  drop(guard);
  assert!(h.base.store.check_task_authorization(&root.id).is_err());

  let handoffs = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&handoffs)))));
  let decision = h.dispatcher.dispatch_pending(&worker.id).await.unwrap();
  assert_eq!(decision["launch"], false);
  assert_eq!(
    decision["reason"],
    format!("closed ancestor task(s): {}; input retained as history", root.id).as_str()
  );
  assert_eq!(
    handoffs.load(Ordering::SeqCst),
    1,
    "the queued retry goes to its launch path, which withholds it"
  );
  assert!(
    h.base
      .store
      .node_state(&worker.id)
      .unwrap()
      .runs
      .terminal_outcome(&retry.id)
      .unwrap()
      .is_none()
  );

  let verify_root =
    h.base.create_task("verify-root", None, TaskProfile::Manager, "Verify root").await;
  assert!(h.base.store.check_task_authorization(&verify_root.id).is_ok());
  let verify = h
    .base
    .store
    .create_task(
      create_request(
        "verify-task",
        Some(&verify_root.id),
        TaskProfile::Worker,
        Some(TaskSpec {
          goal: task_spec_markdown("synthetic verification"),
          repo_path: None,
          base_branch: None,
          task_type: Some(TaskType::Verify),
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
      ),
      TaskCaller::Agent { session_id: verify_root.id.clone() },
      Map::new(),
    )
    .await
    .unwrap();
  h.dispatcher
    .admit_input(
      &verify.id,
      event_types::AGENT_MESSAGE,
      "verify the result",
      ACTOR_AGENT,
      json!({"from_session": verify_root.id}),
    )
    .await
    .unwrap();
  h.dispatcher.set_executor(Some(Arc::new(ScriptedExecutor::new(
    Arc::clone(&h.features.store),
    &h.dispatcher,
    vec![RunOutcomeKind::Success],
  ))));
  let verify_decision = h.dispatcher.dispatch_pending(&verify.id).await.unwrap();
  assert_eq!(verify_decision["launch"], true);
  let verify_finish = h
    .base
    .store
    .load_all_facts(&verify.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::RUN_FINISHED)
    .unwrap();
  assert_eq!(verify_finish["outcome"], "success");
}

#[tokio::test]
async fn profile_changing_agent_create_replay_keeps_the_original_product() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let caller = TaskCaller::Agent { session_id: root.id.clone() };
  let worker = h
    .base
    .store
    .create_task(
      create_request("worker-original", Some(&root.id), TaskProfile::Worker, None),
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap();

  let manager = h
    .base
    .store
    .create_task(
      create_request("manager-original", Some(&root.id), TaskProfile::Manager, None),
      caller.clone(),
      Map::new(),
    )
    .await
    .unwrap();
  let manager_as_worker = h
    .base
    .store
    .create_task(
      create_request("manager-original", Some(&root.id), TaskProfile::Worker, None),
      caller.clone(),
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(manager_as_worker.id, manager.id);
  assert_eq!(manager_as_worker.profile, TaskProfile::Manager);

  for profile in [TaskProfile::Manager, TaskProfile::Worker] {
    let worker_replay = h
      .base
      .store
      .create_task(
        create_request("worker-original", Some(&root.id), profile, None),
        caller.clone(),
        Map::new(),
      )
      .await
      .unwrap();
    assert_eq!(worker_replay.id, worker.id);
    assert_eq!(worker_replay.profile, TaskProfile::Worker);
  }
}

#[tokio::test]
async fn acknowledgement_replays_and_refuses_unknown_inputs() {
  // The acknowledgement contract.
  let h = CompletionHarness::new();
  let task = h.base.create_task("ack", None, TaskProfile::Worker, "Ack").await;
  let input = h
    .dispatcher
    .admit_input(
      &task.id,
      event_types::USER,
      "handled out of band",
      ACTOR_USER,
      json!({"input_id":"input-one"}),
    )
    .await
    .unwrap();
  let caller = CallerIdentity::Operator;
  let first = h
    .completion
    .acknowledge_inputs(
      &task.id,
      "ack-1",
      &[input["id"].as_str().unwrap().to_string()],
      "handled",
      &caller,
    )
    .await
    .unwrap();
  let replay = h
    .completion
    .acknowledge_inputs(
      &task.id,
      "ack-1",
      &[input["id"].as_str().unwrap().to_string()],
      "changed",
      &caller,
    )
    .await
    .unwrap();
  assert_eq!(first, replay);
  let already = h
    .completion
    .acknowledge_inputs(
      &task.id,
      "ack-2",
      &[input["id"].as_str().unwrap().to_string()],
      "handled",
      &caller,
    )
    .await
    .unwrap();
  assert_eq!(already["input_ids"], json!([]));
  assert_eq!(already["already_acknowledged"], json!([input["id"].to_value()]));
  let unknown = h
    .completion
    .acknowledge_inputs(&task.id, "ack-3", &["missing-input".into()], "handled", &caller)
    .await;
  assert!(
    matches!(unknown, Err(StoreError::Conflict(blockers)) if blockers == vec![format!("input(s) not pending for {}: missing-input", task.id)])
  );
}

#[tokio::test]
async fn sequence_completion_requires_proven_run_and_empty_delivery_is_cancelled() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let proven = h
    .create_with_task(
      "proven",
      Some(&root.id),
      TaskProfile::Worker,
      "Proven",
      TaskSpec {
        goal: "Proven sequence.\n\n## Expected Outputs\n- (none)\n".into(),
        ..TaskSpec::default()
      },
    )
    .await;
  let run_dir = h.base.store.run_dir(&proven.id, "run-iter-1");
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("report.md"), "Iteration completed.").unwrap();
  h.register_record(iteration_run(&proven.id, "run-iter-1")).await;
  h.finish(&proven.id, "run-iter-1", RunOutcomeKind::Success).await;
  let dir = tempfile::tempdir().unwrap();
  let repo = dir.path().join("repo");
  synthetic_git_repo(&repo);
  assert!(git(&repo, &["clone", "--bare", ".", "../origin"]).status.success());
  assert!(git(&repo, &["remote", "add", "origin", "../origin"]).status.success());
  assert!(git(&repo, &["commit", "--allow-empty", "-m", "local only"]).status.success());
  let mut unpublished = evidence("local work", &["loop:1"], &["run-iter-1"]);
  unpublished.landing = Some(LandingEvidence {
    branch: "main".into(),
    commit: String::from_utf8(git(&repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().into(),
    repo_path: Some(repo.to_string_lossy().into_owned()),
  });
  let refused = h
    .completion
    .close_sequence_child(&proven.id, "unpublished", SequenceCloseOutcome::Completed, &unpublished)
    .await;
  assert!(
    matches!(refused, Err(StoreError::Conflict(blockers)) if blockers.iter().any(|b| b.contains("ancestry")))
  );

  let result = h
    .completion
    .close_sequence_child(
      &proven.id,
      "improve:1:close",
      SequenceCloseOutcome::Completed,
      &evidence("[Improve loop 1] landed", &["loop:1"], &["run-iter-1"]),
    )
    .await
    .unwrap();
  assert_eq!(result.0, 200);
  assert_eq!(h.base.store.task_state(&proven.id).unwrap(), "completed");
  let close = h
    .base
    .store
    .load_all_facts(&proven.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(close["actor"], ACTOR_SYSTEM);
  assert_eq!(close["outcome"], "completed");
  assert_eq!(close["sequence_outcome"], "completed");
  assert_eq!(close["run_ids"].to_value(), json!(["run-iter-1"]));

  let empty = h.base.create_task("empty", Some(&root.id), TaskProfile::Worker, "Empty").await;
  h.completion
    .close_sequence_child(
      &empty.id,
      "improve:2:close",
      SequenceCloseOutcome::Completed,
      &evidence("[Improve loop 2] landed", &["loop:2"], &[]),
    )
    .await
    .unwrap();
  assert_eq!(h.base.store.task_state(&empty.id).unwrap(), "cancelled");
  let empty_close = h
    .base
    .store
    .load_all_facts(&empty.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(empty_close["outcome"], "cancelled");
  assert_eq!(empty_close["sequence_outcome"], "completed");
  let empty_report = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event["type"] == event_types::CHILD_REPORT && event["child_session_id"] == empty.id
    })
    .unwrap();
  assert_eq!(empty_report["outcome"], "completed");
}

#[tokio::test]
async fn sequence_noncompleted_outcomes_record_evidence_as_content() {
  // Blocked, failed and cancelled outcomes each record their evidence as content.
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let numbered_outcomes = ["blocked", "failed", "cancelled"].into_iter().enumerate();
  for (index, outcome) in numbered_outcomes {
    let child = h
      .base
      .create_task(
        &format!("child-{index}"),
        Some(&root.id),
        TaskProfile::Worker,
        &format!("Child {index}"),
      )
      .await;
    let run_id = format!("run-{index}");
    register_run(&h.base, &child.id, &run_id).await;
    h.finish(&child.id, &run_id, RunOutcomeKind::Failed).await;
    h.completion
      .close_sequence_child(
        &child.id,
        &format!("sequence-close-{index}"),
        match outcome {
          "blocked" => SequenceCloseOutcome::Blocked,
          "failed" => SequenceCloseOutcome::Failed,
          "cancelled" => SequenceCloseOutcome::Cancelled,
          _ => unreachable!(),
        },
        &evidence(&format!("[Improve loop 1] {outcome}"), &["loop:1"], &[&run_id]),
      )
      .await
      .unwrap();
    assert_eq!(h.base.store.task_state(&child.id).unwrap(), "cancelled");
    let close = h
      .base
      .store
      .load_all_facts(&child.id)
      .unwrap()
      .into_iter()
      .find(|event| event["type"] == event_types::TASK_CLOSED)
      .unwrap();
    assert_eq!(close["outcome"], "cancelled");
    assert_eq!(close["sequence_outcome"], outcome);
    assert_eq!(close["run_ids"].to_value(), json!([run_id]));
  }
}

#[tokio::test]
async fn sequence_close_blocks_only_on_execution_not_pending_input() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("sequence", None, TaskProfile::Worker, "Sequence").await;
  register_run(&h.base, &task.id, "run-queued").await;
  h.dispatcher
    .admit_input(
      &task.id,
      event_types::USER,
      "unconsumed note",
      ACTOR_USER,
      json!({"input_id":"pending-note"}),
    )
    .await
    .unwrap();
  let evidence = evidence("[Improve loop 1] blocked", &["loop:1"], &[]);
  let blocked = h
    .completion
    .close_sequence_child(&task.id, "sequence-close", SequenceCloseOutcome::Blocked, &evidence)
    .await;
  assert!(
    matches!(blocked, Err(StoreError::Conflict(blockers)) if blockers == vec!["run run-queued is queued (pending dispatch)".to_string()])
  );
  h.base.store.request_stop(&task.id, "run-queued", "sequence-close").await.unwrap();
  assert_eq!(h.dispatcher.pending_inputs(&task.id).unwrap().len(), 1);
  h.completion
    .close_sequence_child(&task.id, "sequence-close", SequenceCloseOutcome::Blocked, &evidence)
    .await
    .unwrap();
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "cancelled");
}

#[tokio::test]
async fn synthetic_sequence_controller_closes_after_its_live_iteration_finishes() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("sequence-live", None, TaskProfile::Worker, "Sequence").await;
  h.register_record(iteration_run(&task.id, "iteration-run")).await;
  let sequence_completion: Arc<dyn SequenceCompletion> = h.completion.clone();
  let completion_evidence =
    evidence("[Improve loop 1] controller failed", &["loop:1"], &["iteration-run"]);
  let evidence_json = serde_json::to_value(&completion_evidence).unwrap();

  let refused = sequence_completion
    .close_sequence_child(&task.id, "loop-close", "failed", &evidence_json)
    .await;
  assert!(
    matches!(refused, Err(StoreError::Conflict(blockers)) if blockers.iter().any(|blocker| blocker.contains("iteration-run")))
  );
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "open");

  h.finish(&task.id, "iteration-run", RunOutcomeKind::Success).await;
  let (status, closed) = sequence_completion
    .close_sequence_child(&task.id, "loop-close", "failed", &evidence_json)
    .await
    .unwrap();
  assert_eq!(status, 200);
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "cancelled");
  let close = h
    .base
    .store
    .load_all_facts(&task.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(closed["closed_event_id"], close["id"].to_value());
  assert_eq!(close["sequence_outcome"], "failed");
  assert_eq!(close["run_ids"].to_value(), json!(["iteration-run"]));
}

#[tokio::test]
async fn sequence_close_replays_races_repeats_and_post_reopen_calls() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Worker, "Child").await;
  let wakes = Arc::new(AtomicUsize::new(0));
  h.dispatcher.set_executor(Some(Arc::new(WakeCountingExecutor(Arc::clone(&wakes)))));
  let completion_evidence = evidence("[Improve loop 1] blocked", &["loop:1"], &[]);
  let (first, second) = tokio::join!(
    h.completion.close_sequence_child(
      &child.id,
      "improve:1:close",
      SequenceCloseOutcome::Blocked,
      &completion_evidence,
    ),
    h.completion.close_sequence_child(
      &child.id,
      "improve:1:close",
      SequenceCloseOutcome::Blocked,
      &completion_evidence,
    ),
  );
  let first = first.unwrap();
  let second = second.unwrap();
  assert_eq!(first.1["closed_event_id"], second.1["closed_event_id"]);
  let close_count = h
    .base
    .store
    .load_all_facts(&child.id)
    .unwrap()
    .iter()
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .count();
  let report_count = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .count();
  assert_eq!(close_count, 1);
  assert_eq!(report_count, 1);
  assert_eq!(wakes.load(Ordering::SeqCst), 1);

  let replay = h
    .completion
    .close_sequence_child(
      &child.id,
      "improve:1:close",
      SequenceCloseOutcome::Failed,
      &evidence("other", &["other"], &[]),
    )
    .await
    .unwrap();
  assert_eq!(replay.1["closed_event_id"], first.1["closed_event_id"]);
  h.completion
    .restore_task(&child.id, "reopen-1", "operator retry", &CallerIdentity::Operator)
    .await
    .unwrap();
  let after_reopen = h
    .completion
    .close_sequence_child(
      &child.id,
      "improve:1:close",
      SequenceCloseOutcome::Blocked,
      &completion_evidence,
    )
    .await
    .unwrap();
  assert_eq!(after_reopen.1["closed_event_id"], first.1["closed_event_id"]);
  assert_eq!(h.base.store.task_state(&child.id).unwrap(), "open");
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recovered_sequence_close_report_takes_the_sequence_outcome() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = h.base.create_task("child", Some(&root.id), TaskProfile::Worker, "Child").await;
  let close = control_events::build_control_event(
    event_types::TASK_CLOSED,
    ACTOR_SYSTEM,
    &child.id,
    Some(&control_events::stable_close_event_id(&child.id, "loop-close")),
    None,
    [
      ("request_id".into(), json!("loop-close")),
      ("outcome".into(), json!("cancelled")),
      ("summary".into(), json!("[Improve loop 1] blocked")),
      ("result_refs".into(), json!(["loop:1"])),
      ("run_ids".into(), json!([])),
      ("report_to".into(), json!(root.id)),
      ("sequence_outcome".into(), json!("blocked")),
    ],
  );
  let guard = h.base.store.control_lock().await;
  h.base.store.append_control_fact(&guard, &child.id, close).await.unwrap();
  drop(guard);
  assert!(
    h.base
      .store
      .load_all_facts(&root.id)
      .unwrap()
      .iter()
      .all(|event| event["type"] != event_types::CHILD_REPORT)
  );
  let delivered = h.dispatcher.recover_pending_reports(&child.id).await.unwrap();
  assert_eq!(delivered.len(), 1);
  assert_eq!(delivered[0]["outcome"], "blocked");
  assert_eq!(delivered[0]["summary"], "[Improve loop 1] blocked");
}

#[tokio::test]
async fn recovered_close_report_is_deferred_only_for_the_recipients_own_close() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let cases = [
    ("own-cancel", "cancelled", ACTOR_AGENT, None, true),
    ("own-archive", "archived", ACTOR_AGENT, Some(root.id.as_str()), true),
    ("system-cancel", "cancelled", ACTOR_SYSTEM, None, false),
  ];
  for (name, outcome, actor, archived_by, deferred) in cases {
    let child = h.base.create_task(name, Some(&root.id), TaskProfile::Worker, name).await;
    // The stored close without its report, as a crash between the two appends leaves it.
    let close = control_events::close_event(control_events::CloseFact {
      session_id: &child.id,
      request_id: name,
      outcome,
      summary: name,
      result_refs: &[],
      run_ids: &[],
      report_to: Some(&root.id),
      sequence_outcome: None,
      archived_with: None,
      archived_by,
      actor,
    });
    let guard = h.base.store.control_lock().await;
    h.base.store.append_control_fact(&guard, &child.id, close).await.unwrap();
    drop(guard);
    let delivered = h.dispatcher.recover_pending_reports(&child.id).await.unwrap();
    assert_eq!(delivered.len(), 1, "{name}");
    let mark = if deferred { json!(true) } else { Value::Null };
    assert_eq!(delivered[0][event_types::NO_WAKE].to_value(), mark, "{name}");
  }
  let pending = h.dispatcher.pending_inputs(&root.id).unwrap();
  assert_eq!(pending.len(), 1, "only the system's cancel asks for a turn");
}

#[tokio::test]
async fn close_clears_candidates_and_reopen_opens_a_fresh_boundary() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  h.dispatcher
    .admit_input(
      &root.id,
      event_types::USER,
      "old input",
      ACTOR_USER,
      json!({"input_id":"old-input"}),
    )
    .await
    .unwrap();
  h.completion
    .archive_subtree(
      &root.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  assert!(h.dispatcher.pending_inputs(&root.id).unwrap().is_empty());
  let restored = h
    .completion
    .restore_task(&root.id, "restore-root", "sidebar unarchive", &CallerIdentity::Operator)
    .await
    .unwrap();
  assert_eq!(restored["restored"], json!([root.id]));
  h.dispatcher
    .admit_input(
      &root.id,
      event_types::USER,
      "fresh input",
      ACTOR_USER,
      json!({"input_id":"fresh-input"}),
    )
    .await
    .unwrap();
  let pending = h.dispatcher.pending_inputs(&root.id).unwrap();
  assert_eq!(
    pending.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
    ["fresh-input"]
  );
}

#[tokio::test]
async fn restore_brings_archived_ancestor_chain_and_leaves_siblings() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let middle = h.base.create_task("middle", Some(&root.id), TaskProfile::Manager, "Middle").await;
  let leaf = h.base.create_task("leaf", Some(&middle.id), TaskProfile::Worker, "Leaf").await;
  let sibling =
    h.base.create_task("sibling", Some(&middle.id), TaskProfile::Worker, "Sibling").await;
  h.completion
    .archive_subtree(
      &root.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  let restored = h
    .completion
    .restore_task(&leaf.id, "restore-chain", "sidebar unarchive", &CallerIdentity::Operator)
    .await
    .unwrap();
  assert_eq!(restored["restored"], json!([root.id, middle.id, leaf.id]));
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&middle.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&leaf.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&sibling.id).unwrap(), "archived");
  for node in [&root.id, &middle.id, &leaf.id] {
    let events = h.base.store.load_all_facts(node).unwrap();
    let close_id =
      events.iter().find(|event| event["type"] == event_types::TASK_CLOSED).unwrap()["id"].clone();
    let reopen = events.iter().find(|event| event["type"] == event_types::TASK_REOPENED).unwrap();
    assert_eq!(reopen["reason"], "sidebar unarchive");
    assert_eq!(reopen["closed_event_id"], close_id);
  }
}

#[tokio::test]
async fn restore_of_open_node_is_noop_and_operator_only() {
  let h = CompletionHarness::new();
  let task = h.base.create_task("open", None, TaskProfile::Worker, "Open").await;
  assert_eq!(
    h.completion
      .restore_task(&task.id, "no-op", "sidebar unarchive", &CallerIdentity::Operator)
      .await
      .unwrap()["restored"],
    json!([])
  );
  let session = CallerIdentity::Session { session_id: task.id.clone() };
  for caller in [session, agent(&task.id, "run")] {
    let denied = h.completion.restore_task(&task.id, "agent", "no", &caller).await;
    assert!(matches!(denied, Err(StoreError::Forbidden(_))), "{caller:?}: {denied:?}");
  }
}

/// A user message to a worker that finished gets the refusal over the chat route, with no input queued.
#[tokio::test]
async fn user_message_to_a_finished_worker_is_refused_over_the_chat_route() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = h.base.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  h.base.close_task(&worker.id, "close-worker", None).await;

  let request = Request::builder()
    .method(Method::POST)
    .uri(format!("/api/chat/{}/message", worker.id))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"content":"after the finish","request_id":"finished-user-send"}).to_string(),
    ))
    .unwrap();
  let response = routes::routes(&h.tasks).oneshot(request).await.unwrap();
  assert_eq!(response.status(), StatusCode::FORBIDDEN);
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let detail =
    serde_json::from_slice::<Value>(&body).unwrap()["detail"].as_str().unwrap().to_string();
  assert!(detail.contains(&worker.id) && detail.contains("parent manager session"), "{detail}");
  assert!(h.dispatcher.pending_inputs(&worker.id).unwrap().is_empty());
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "completed");
}

#[tokio::test]
async fn user_message_restores_archived_chain_and_becomes_its_only_pending_input() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let middle = h.base.create_task("middle", Some(&root.id), TaskProfile::Manager, "Middle").await;
  let leaf = h.base.create_task("leaf", Some(&middle.id), TaskProfile::Worker, "Leaf").await;
  let old_input = h
    .dispatcher
    .admit_input(
      &leaf.id,
      event_types::USER,
      "old input",
      ACTOR_USER,
      json!({"input_id":"old-input"}),
    )
    .await
    .unwrap();
  h.completion
    .archive_subtree(
      &root.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  let nodes = [&root.id, &middle.id, &leaf.id];
  let mut subscriptions =
    nodes.map(|node| h.base.store.subscribe(&charliebot_store::session_channel(node)));

  let refused = h
    .dispatcher
    .admit_input(
      &leaf.id,
      event_types::AGENT_MESSAGE,
      "agent continuation",
      ACTOR_AGENT,
      json!({"from_session": middle.id}),
    )
    .await;
  assert!(matches!(refused, Err(StoreError::Archived(_))));

  let input = h
    .dispatcher
    .admit_input(
      &leaf.id,
      event_types::USER,
      "continue from here",
      ACTOR_USER,
      json!({"input_id":"new-input"}),
    )
    .await
    .unwrap();
  assert_eq!(input["id"], "new-input");
  let node_subscriptions = nodes.into_iter().zip(subscriptions.iter_mut());
  for (node, subscription) in node_subscriptions {
    assert_eq!(h.base.store.task_state(node).unwrap(), "open");
    let events = h.base.store.load_all_facts(node).unwrap();
    let reopens =
      events.iter().filter(|event| event["type"] == event_types::TASK_REOPENED).collect::<Vec<_>>();
    assert_eq!(reopens.len(), 1);
    assert_eq!(reopens[0]["reason"], "user message");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
      .await
      .expect("reopen announcement arrives")
      .expect("session stream stays open");
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["type"], "message");
    assert_eq!(frame["message"]["id"], reopens[0]["id"].to_value());
  }
  let pending = h.dispatcher.pending_inputs(&leaf.id).unwrap();
  assert_eq!(
    pending.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
    ["new-input"]
  );
  assert_ne!(old_input["id"], input["id"]);
}

#[tokio::test]
async fn user_message_route_restores_the_chain_and_refuses_archived_agent_input() {
  let h = CompletionHarness::new();
  fs::write(
    h.base._home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("synthetic credentials are written to test home");
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let middle = h.base.create_task("middle", Some(&root.id), TaskProfile::Manager, "Middle").await;
  let leaf = h.base.create_task("leaf", Some(&middle.id), TaskProfile::Worker, "Leaf").await;
  h.completion
    .archive_subtree(
      &root.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  h.register_record(live_run(&middle.id, "manager-run", RunKind::ManagerTurn)).await;

  let token = run_token::sign_run_token(
    &RunTokenClaims {
      session_id: middle.id.clone(),
      run_id: "manager-run".into(),
      agent: "synthetic".into(),
    },
    ACCESS_KEY,
  )
  .unwrap();
  let app = routes::routes(&h.tasks);
  let agent_request = Request::builder()
    .method(Method::POST)
    .uri(format!("/api/chat/{}/message", leaf.id))
    .header(header::AUTHORIZATION, format!("Bearer {token}"))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"content":"keep going","request_id":"archived-agent-send"}).to_string(),
    ))
    .unwrap();
  let response = app.clone().oneshot(agent_request).await.unwrap();
  let status = response.status();
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(status, StatusCode::CONFLICT);
  let detail =
    serde_json::from_slice::<Value>(&body).unwrap()["detail"].as_str().unwrap().to_string();
  assert_eq!(
    detail,
    format!(
      concat!(
        "task {} has ended and is archived; to continue its work, dispatch a new task ",
        "that carries the commits already on its task branch"
      ),
      leaf.id
    )
  );
  assert!(h.dispatcher.pending_inputs(&leaf.id).unwrap().is_empty());

  let user_request = Request::builder()
    .method(Method::POST)
    .uri(format!("/api/chat/{}/message", leaf.id))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"content":"continue from here","request_id":"archived-user-send"}).to_string(),
    ))
    .unwrap();
  let response = app.oneshot(user_request).await.unwrap();
  let status = response.status();
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let body: Value = serde_json::from_slice(&body).unwrap();
  assert_eq!(status, StatusCode::ACCEPTED);
  assert_eq!(body["status"], "accepted");
  for node in [&root.id, &middle.id, &leaf.id] {
    assert_eq!(h.base.store.task_state(node).unwrap(), "open");
    let reopens = h
      .base
      .store
      .load_all_facts(node)
      .unwrap()
      .into_iter()
      .filter(|event| event["type"] == event_types::TASK_REOPENED)
      .collect::<Vec<_>>();
    assert_eq!(reopens.len(), 1);
    assert_eq!(reopens[0]["reason"], "user message");
  }
  let pending = h.dispatcher.pending_inputs(&leaf.id).unwrap();
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0]["id"].to_value(), body["input_event_id"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn archive_cancel_reopen_routes_and_scope() {
  let h = CompletionHarness::new();
  fs::write(
    h.base._home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("synthetic credentials are written to test home");
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = h.base.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  let other = h.base.create_task("other", None, TaskProfile::Manager, "Other").await;
  h.register_record(live_run(&other.id, "agent-run", RunKind::ManagerTurn)).await;
  let token = run_token::sign_run_token(
    &RunTokenClaims {
      session_id: other.id.clone(),
      run_id: "agent-run".into(),
      agent: "synthetic".into(),
    },
    ACCESS_KEY,
  )
  .unwrap();
  let app = routes::routes(&h.tasks);
  let call = |path: String, auth: Option<String>, body: Option<Value>| {
    let app = app.clone();
    async move {
      let mut builder = Request::builder().method(Method::POST).uri(path);
      if let Some(auth) = auth {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {auth}"));
      }
      let request = match body {
        Some(body) => builder
          .header(header::CONTENT_TYPE, "application/json")
          .body(Body::from(body.to_string()))
          .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
      };
      let response = app.oneshot(request).await.unwrap();
      let status = response.status();
      let raw = to_bytes(response.into_body(), usize::MAX).await.unwrap();
      let value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(&raw).unwrap() };
      (status, value)
    }
  };

  // An agent token may not archive a task outside its subtree without the non-child confirmation.
  let (status, body) = call(
    format!("/api/sessions/{}/archive", root.id),
    Some(token.clone()),
    Some(json!({"request_id": "wrong-task"})),
  )
  .await;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert!(
    body["detail"].as_str().is_some_and(|detail| detail.contains("--archive-non-child")),
    "{}",
    body["detail"]
  );

  // The operator archives the open subtree, descendants included.
  let (status, body) = call(
    format!("/api/sessions/{}/archive", root.id),
    None,
    Some(json!({"request_id": "archive-root"})),
  )
  .await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body, json!({"archived": [root.id.clone(), worker.id.clone()]}));
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "archived");
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "archived");

  // Unarchive is operator action too; an agent token cannot mutate.
  let (status, _) =
    call(format!("/api/sessions/{}/unarchive", root.id), Some(token.clone()), None).await;
  assert_eq!(status, StatusCode::FORBIDDEN);
  let (status, body) =
    call(format!("/api/sessions/{}/unarchive", root.id), None, Some(json!({}))).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["restored"], json!([root.id.clone()]));
  assert_eq!(h.base.store.task_state(&root.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "archived");

  // Cancel preserves history and stays visible (an end state like archive).
  let (status, body) = call(
    format!("/api/sessions/{}/cancel", root.id),
    None,
    Some(json!({"request_id": "route-5", "reason": "not needed"})),
  )
  .await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["task_state"], "cancelled");
  let (status, _) = call(
    format!("/api/sessions/{}/cancel", root.id),
    None,
    Some(json!({"request_id": "route-6", "reason": "again"})),
  )
  .await;
  assert_eq!(status, StatusCode::CONFLICT);

  // With `non_child` in the body the same token archives a task outside its subtree, and the close fact
  // names the caller.
  let extra = h.base.create_task("extra", None, TaskProfile::Manager, "Extra").await;
  let (status, body) = call(
    format!("/api/sessions/{}/archive", extra.id),
    Some(token),
    Some(json!({"request_id": "agent-non-child", "non_child": true})),
  )
  .await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body, json!({"archived": [extra.id.clone()]}));
  let close = h
    .base
    .store
    .load_all_facts(&extra.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .unwrap();
  assert_eq!(close["archived_by"], other.id);
}

#[tokio::test]
async fn unarchive_route_restores_the_chain_and_reports_the_ids() {
  let h = CompletionHarness::new();
  let archived_root =
    h.base.create_task("archived-root", None, TaskProfile::Manager, "Archived root").await;
  let archived_branch = h
    .base
    .create_task("archived-branch", Some(&archived_root.id), TaskProfile::Worker, "Archived branch")
    .await;
  let archived_sibling = h
    .base
    .create_task(
      "archived-sibling",
      Some(&archived_root.id),
      TaskProfile::Worker,
      "Archived sibling",
    )
    .await;
  h.completion
    .archive_subtree(
      &archived_root.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  let restored =
    h.post(&format!("/api/sessions/{}/unarchive", archived_branch.id), json!({})).await;
  assert_eq!(restored, (StatusCode::OK, json!({"restored":[archived_root.id,archived_branch.id]})));
  assert_eq!(h.base.store.task_state(&archived_root.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&archived_branch.id).unwrap(), "open");
  assert_eq!(h.base.store.task_state(&archived_sibling.id).unwrap(), "archived");
}

#[tokio::test]
async fn agent_cancel_route_checks_direct_child_scope_and_unarchive_is_operator_only() {
  let h = CompletionHarness::new();
  fs::write(
    h.base._home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("synthetic credentials are written to test home");
  let parent = h.base.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = h.base.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  register_run(&h.base, &child.id, "queued-run").await;
  let other = h.base.create_task("other", None, TaskProfile::Manager, "Other").await;
  let foreign_child = h
    .base
    .create_task("foreign-child", Some(&other.id), TaskProfile::Worker, "Foreign child")
    .await;
  h.register_record(live_run(&parent.id, "parent-run", RunKind::ManagerTurn)).await;
  h.register_record(live_run(&other.id, "other-run", RunKind::ManagerTurn)).await;
  let archived_child = h
    .base
    .create_task("archived-child", Some(&parent.id), TaskProfile::Worker, "Archived child")
    .await;
  h.completion
    .archive_subtree(
      &archived_child.id,
      Some("archive-test"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();

  let token = |session_id: &str, run_id: &str| {
    run_token::sign_run_token(
      &RunTokenClaims {
        session_id: session_id.into(),
        run_id: run_id.into(),
        agent: "synthetic".into(),
      },
      ACCESS_KEY,
    )
    .unwrap()
  };
  let app = routes::routes(&h.tasks);
  let call_agent = |path: String, auth: String, body: Value| {
    let app = app.clone();
    async move {
      let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {auth}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
      let response = app.oneshot(request).await.unwrap();
      let status = response.status();
      let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
      (status, serde_json::from_slice::<Value>(&body).unwrap())
    }
  };

  let accepted = call_agent(
    format!("/api/sessions/{}/cancel", child.id),
    token(&parent.id, "parent-run"),
    json!({"request_id":"agent-cancel","reason":"obsolete delegation"}),
  )
  .await;
  assert_eq!(accepted.0, StatusCode::OK);
  assert_eq!(accepted.1["task_state"], "cancelled");
  assert_eq!(
    accepted.1["stopped_runs"],
    json!([{"run_id":"queued-run","outcome":"never_launched"}])
  );
  let denied = call_agent(
    format!("/api/sessions/{}/cancel", foreign_child.id),
    token(&parent.id, "parent-run"),
    json!({"request_id":"agent-cancel-2","reason":"not my child"}),
  )
  .await;
  assert_eq!(denied.0, StatusCode::FORBIDDEN);
  assert_eq!(denied.1["detail"], "an agent may only cancel a direct child of its own task");
  let restore_denied = call_agent(
    format!("/api/sessions/{}/unarchive", archived_child.id),
    token(&parent.id, "parent-run"),
    json!({}),
  )
  .await;
  assert_eq!(restore_denied.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
#[ignore = "integration"]
async fn agent_cancel_route_stops_a_live_worker_and_returns_its_outcome() {
  let h = CompletionHarness::new();
  fs::write(
    h.base._home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("synthetic credentials are written to test home");
  let parent = h.base.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  h.register_record(live_run(&parent.id, "parent-run", RunKind::ManagerTurn)).await;
  let worker = h.base.create_task("worker", Some(&parent.id), TaskProfile::Worker, "Worker").await;
  let process_guard = ProcessGroupGuard::new();
  let mut command = Command::new("/bin/sleep");
  command.arg("60").env(CHARLIEBOT_HOME_ENV, h.base._home.path()).process_group(0);
  let mut process = command.spawn().unwrap();
  wait_for_stub_home(&process, h.base._home.path());
  let pid = process.id();
  process_guard.track(pid);
  let pid_start = proc_identity::read_pid_stat(pid).unwrap().pid_start;
  let mut run = new_run(&worker.id, "worker-run");
  run.pid = Some(pid);
  run.pid_start = Some(pid_start);
  run.started_at = Some(UtcDateTime::now());
  h.register_record(run).await;

  let token = run_token::sign_run_token(
    &RunTokenClaims {
      session_id: parent.id.clone(),
      run_id: "parent-run".into(),
      agent: "synthetic".into(),
    },
    ACCESS_KEY,
  )
  .unwrap();
  let response = routes::routes(&h.tasks)
    .oneshot(
      Request::builder()
        .method(Method::POST)
        .uri(format!("/api/sessions/{}/cancel", worker.id))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"request_id":"cancel-live-worker","reason":"stop"}).to_string()))
        .unwrap(),
    )
    .await
    .unwrap();
  let status = response.status();
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let body: Value = serde_json::from_slice(&body).unwrap();

  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["task_state"], "cancelled");
  assert_eq!(body["stopped_runs"], json!([{"run_id":"worker-run","outcome":"interrupted"}]));
  assert_eq!(body["cancelled_triggers"], json!([]));
  assert!(process.try_wait().unwrap().is_some());
  assert_eq!(
    terminal_outcome(&h.base.store.load_all_facts(&worker.id).unwrap(), "worker-run").unwrap(),
    Some(RunOutcomeKind::Interrupted)
  );
}

/// A running copy of the workspace's `fake_program` helper named `name`, whose `/proc/<pid>/exe` file name is `name`.
/// The copy plays the role `name` from the `probe.json` beside it and sleeps until the test stops it; a renamed copy
/// of the system sleep cannot serve, because where sleep is a multicall binary the copy exits at once. The fake
/// session cgroup lists its pid, and the close's browser sweep reads that list.
fn sleep_stub(
  directory: &Path,
  name: &str,
  home: &Path,
) -> (std::process::Child, std::path::PathBuf) {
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
/// stub stays up until the test stops it. Roles already in the file keep their steps.
fn write_sleep_probe(directory: &Path, name: &str) {
  let path = directory.join(charliebot_core::paths::PROBE_FILE_NAME);
  let mut roles: Map<String, Value> = fs::read_to_string(&path)
    .ok()
    .and_then(|text| serde_json::from_str(&text).ok())
    .unwrap_or_default();
  roles.insert(name.to_string(), json!([{"sleep_ms": 300_000}, {"exit": 0}]));
  fs::write(&path, Value::Object(roles).to_string()).expect("the probe steps are written");
}

/// Returns once `child`'s exec environment names `home` as its `CHARLIEBOT_HOME`. A `/proc/<pid>/environ` read just
/// after the spawn can show the parent's environment, which under an agent run names the real home, so a stop that
/// reads it counts the stub as another home's process. The stub's own environment shows the home once exec
/// completes. The deadline fails the test with the pid it waited for.
fn wait_for_stub_home(child: &std::process::Child, home: &Path) {
  let pid = child.id();
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  loop {
    if exec_environment_names_home(pid, home) {
      return;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "pid {pid} never showed {CHARLIEBOT_HOME_ENV}={} in its exec environment",
      home.display()
    );
    std::thread::sleep(std::time::Duration::from_millis(5));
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

#[tokio::test]
#[ignore = "integration"]
async fn closing_a_task_starts_the_session_browser_sweep() {
  let _base_lock = CGROUP_BASE_TEST_LOCK.lock().await;
  let h = CompletionHarness::new();
  let caller = CallerIdentity::Operator;
  // A manager close: a worker cancel also stops every process in its cgroup, which this test keeps as a bystander.
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let directory = tempfile::tempdir().unwrap();
  let base = directory.path().join("cgroup-base");
  let slice = charliebot_core::cgroup::agents_slice_dir(&base);
  let cgroup = charliebot_core::cgroup::session_cgroup_path(&slice, &manager.id);
  fs::create_dir_all(&cgroup).unwrap();
  let (mut browser, _) = sleep_stub(directory.path(), "chrome", h.base._home.path());
  let (mut bystander, _) = sleep_stub(directory.path(), "sleeper", h.base._home.path());
  fs::write(cgroup.join("cgroup.procs"), format!("{}\n{}\n", browser.id(), bystander.id()))
    .unwrap();

  {
    let _base_guard = charliebot_core::cgroup::use_test_cgroup_base_dir(base);
    h.completion.cancel_task(&manager.id, "cancel-manager", "stop", &caller).await.unwrap();
    // The close does not wait for the spawned sweep: poll until its SIGKILL lands.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while browser.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  }
  assert!(browser.try_wait().unwrap().is_some(), "the close ended the session's chrome stub");
  assert!(bystander.try_wait().unwrap().is_none(), "the plain sleep stays");
  bystander.kill().unwrap();
  bystander.wait().unwrap();
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_cancel_ends_a_detached_process_in_its_real_session_cgroup() {
  let _base_lock = CGROUP_BASE_TEST_LOCK.lock().await;
  let h = CompletionHarness::new();
  let caller = CallerIdentity::Operator;
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  // The real cgroup base is shared by every test process on the host, and a task id is a hash of its request id. Other
  // tests cancel a "worker" under a "manager" against that base, so a fixed request id would put this test's process in
  // a cgroup their cancels empty. A fresh request id gives this test a cgroup no other test names.
  let worker_request = format!("worker-{}", uuid::Uuid::new_v4());
  let worker =
    h.base.create_task(&worker_request, Some(&manager.id), TaskProfile::Worker, "Worker").await;
  // The host's real session cgroup under the agents slice: the detached sleep is in its own process group, so no run
  // stop reaches it.
  let base = charliebot_core::cgroup::session_cgroup_base_dir();
  let slice = charliebot_core::cgroup::agents_slice_dir(&base);
  let cgroup = charliebot_core::cgroup::session_cgroup_path(&slice, &worker.id);
  let _remove_cgroup = RemoveSessionCgroup { base: base.clone(), session_id: worker.id.clone() };
  fs::create_dir(&cgroup).expect("the agents slice creates the worker's session cgroup");
  let mut detached = charliebot_shell_harness::spawn(
    Command::new("sleep").arg("300").env(CHARLIEBOT_HOME_ENV, h.base._home.path()).process_group(0),
  );
  wait_for_stub_home(&detached, h.base._home.path());
  fs::write(cgroup.join("cgroup.procs"), format!("{}\n", detached.id())).unwrap();
  let before = fs::read_to_string(cgroup.join("cgroup.procs")).unwrap();
  assert!(
    before.split_whitespace().any(|pid| pid == detached.id().to_string()),
    "the detached process is in the worker's cgroup before cancel: {before:?}"
  );

  let result = h.completion.cancel_task(&worker.id, "cancel-worker", "stop", &caller).await;
  // A server that boots meanwhile, another test's included, removes every empty session cgroup under the real slice. The
  // kernel removes only an empty one, so a directory that is gone lists no process.
  let listed = match fs::read_to_string(cgroup.join("cgroup.procs")) {
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
    listed => listed.unwrap(),
  };
  let exited = detached.try_wait().unwrap();

  let result = result.expect("the worker cancel succeeds once its session cgroup is empty");
  assert_eq!(
    result["stopped_processes"],
    json!(1),
    "the output names the one process stopped; cgroup.procs={listed:?}, process_exit={exited:?}"
  );
  assert_eq!(listed, "", "the session cgroup is empty after the cancel");
  assert!(exited.is_some(), "the detached process is gone");
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_cancel_reports_a_cgroup_it_cannot_empty_and_a_retry_finishes_the_stop() {
  let _base_lock = CGROUP_BASE_TEST_LOCK.lock().await;
  let h = CompletionHarness::new();
  let caller = CallerIdentity::Operator;
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let worker = h.base.create_task("worker", Some(&manager.id), TaskProfile::Worker, "Worker").await;
  let directory = tempfile::tempdir().unwrap();
  let base = directory.path().join("cgroup-base");
  let slice = charliebot_core::cgroup::agents_slice_dir(&base);
  let cgroup = charliebot_core::cgroup::session_cgroup_path(&slice, &worker.id);
  fs::create_dir_all(&cgroup).unwrap();
  let procs = cgroup.join("cgroup.procs");
  // The fake cgroup keeps listing this process after the stop signals it, so the stop cannot empty the cgroup.
  let (mut stuck, _) = sleep_stub(directory.path(), "sleeper", h.base._home.path());
  fs::write(&procs, format!("{}\n", stuck.id())).unwrap();
  let _base_guard = charliebot_core::cgroup::use_test_cgroup_base_dir(base);

  let first = h.completion.cancel_task(&worker.id, "cancel-worker", "stop", &caller).await.expect(
    "the close is recorded, so a cgroup the stop cannot empty is answered with its failure",
  );
  assert_eq!(
    first["stopped_processes"],
    json!(null),
    "the count of processes signalled is unknown"
  );
  let failures = first["failures"].to_string();
  assert!(
    failures.contains(&cgroup.display().to_string()),
    "the answer names the cgroup: {failures}"
  );
  assert!(
    failures.contains(&format!("[{}]", stuck.id())),
    "the answer names the pid left: {failures}"
  );
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "cancelled", "the close stays recorded");

  // The process has left the cgroup by the retry, which repeats the request id: the replay finishes the stop.
  fs::write(&procs, "").unwrap();
  let retry = h.completion.cancel_task(&worker.id, "cancel-worker", "stop", &caller).await;
  stuck.wait().unwrap();
  let retry = retry.expect("the retry with the same request id finishes the stop");
  assert_eq!(retry["stopped_processes"], json!(0), "the retry finds the cgroup already empty");
  assert_eq!(retry["failures"], json!([]), "the retry has no failure left to report");
}

/// Starts each launched run as the production launch does: it registers the run record and leaves the run live. A
/// wake therefore leaves a run that is newer than the run it woke.
struct RunStartingExecutor {
  store: Arc<charliebot_store::Store>,
  next_run: AtomicUsize,
}

impl DispatchExecutor for RunStartingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      let run_id = match launch_run_id {
        Some(run_id) => run_id.to_string(),
        None => format!("wake-run-{}", self.next_run.fetch_add(1, Ordering::SeqCst) + 1),
      };
      let guard = self.store.control_lock().await;
      self
        .store
        .register_run_locked(
          &guard,
          session_id,
          live_run(session_id, &run_id, RunKind::ManagerTurn),
          None,
        )
        .await?;
      Ok(Some(run_id))
    })
  }
}

fn use_run_starting_executor(h: &CompletionHarness) {
  h.dispatcher.set_executor(Some(Arc::new(RunStartingExecutor {
    store: Arc::clone(&h.base.store),
    next_run: AtomicUsize::new(0),
  })));
}

fn blocked_notices(h: &CompletionHarness, session_id: &str, request_id: &str) -> usize {
  let notice_id = control_events::stable_close_blocked_notice_id(session_id, request_id);
  h.base
    .store
    .load_all_facts(session_id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::SCHEDULED_TRIGGER && event["id"] == notice_id)
    .count()
}

fn child_report_count(h: &CompletionHarness, parent_id: &str) -> usize {
  h.base
    .store
    .load_all_facts(parent_id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"] == event_types::CHILD_REPORT)
    .count()
}

/// Archives `session_id` from its own live run, as the agent's `charliebot session archive` does.
async fn archive_from_run(
  h: &CompletionHarness,
  session_id: &str,
  run_id: &str,
  request_id: &str,
) -> (usize, Value) {
  h.completion
    .archive_task(
      session_id,
      request_id,
      &evidence("page delivered", &[format!("run:{run_id}").as_str()], &[run_id]),
      &agent(session_id, run_id),
      false,
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "integration"]
async fn user_approved_archive_waits_for_the_view_and_closes_when_the_view_clears_has_unread() {
  // The turn's web reply set has_unread, so the archive holds. The run end neither closes it nor sends a blocked
  // notice, and the view that clears the flag completes it and reports to the parent.
  let h = CompletionHarness::new();
  let parent = h.base.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let manager =
    h.base.create_task("manager", Some(&parent.id), TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();

  let (status, body) = archive_from_run(&h, &manager.id, "owner-run", "await-view").await;
  assert_eq!(status, 202);
  assert_eq!(body, json!({"archived": [], "pending": "closes when the user opens this session"}));

  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");
  assert_eq!(blocked_notices(&h, &manager.id, "await-view"), 0);
  assert_eq!(child_report_count(&h, &parent.id), 0);

  h.base.store.mark_read(&manager.id).await.unwrap();
  h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "archived");
  assert_eq!(child_report_count(&h, &parent.id), 1);
}

#[tokio::test]
async fn a_user_reopen_voids_the_close_requests_saved_before_it() {
  // Two requests belong to one run. The first closes the task, and the second must not close it after the user restores
  // the task. A new request made after the restore still closes.
  let h = CompletionHarness::new();
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "before-reopen").await.0, 202);
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "second-before-reopen").await.0, 202);
  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;
  h.base.store.mark_read(&manager.id).await.unwrap();
  h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "archived");

  h.completion
    .restore_task(&manager.id, "reopen", "sidebar unarchive", &CallerIdentity::Operator)
    .await
    .unwrap();
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");
  let closes_after_reopen = task_closed_count(&h, &manager.id);

  h.base.store.mark_unread(&manager.id).await.unwrap();
  h.base.store.mark_read(&manager.id).await.unwrap();
  h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();
  assert_eq!(
    task_closed_count(&h, &manager.id),
    closes_after_reopen,
    "the read path writes no close"
  );
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");

  h.register_record(live_run(&manager.id, "after-reopen-run", RunKind::ManagerTurn)).await;
  assert_eq!(archive_from_run(&h, &manager.id, "after-reopen-run", "after-reopen").await.0, 202);
  h.finish(&manager.id, "after-reopen-run", RunOutcomeKind::Success).await;
  assert_eq!(
    h.base.store.task_state(&manager.id).unwrap(),
    "archived",
    "a close request made after the reopen closes"
  );
}

#[tokio::test]
async fn a_close_request_snapshot_cannot_close_after_a_user_restore() {
  let h = CompletionHarness::new();
  // The session id derives from the request id, and the interleave hold matches by session id. A name that other tests
  // share would let their recheck take this test's hold, so this request id is unique to the test.
  let manager = h.base.create_task("snapshot-manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "before-reopen").await.0, 202);
  {
    let guard = h.base.store.control_lock().await;
    h.base
      .store
      .record_finish_locked(
        guard,
        &manager.id,
        "owner-run",
        RunOutcome::new(RunOutcomeKind::Success),
      )
      .await
      .unwrap();
  }

  let completion = Arc::clone(&h.completion);
  let session_id = manager.id.clone();
  let action_session_id = session_id.clone();
  interleave::hold(point::CLOSE_REQUESTS_CAPTURED, &session_id, move || {
    Box::pin(async move {
      let session_id = action_session_id;
      assert_eq!(
        completion
          .archive_subtree(
            &session_id,
            Some("manual-archive"),
            "archived before the saved request recheck",
            &[],
            &[],
            &ArchiveAuthority::Operator,
          )
          .await
          .unwrap(),
        vec![session_id.clone()]
      );
      let restored = completion
        .restore_task(&session_id, "restore-race", "sidebar unarchive", &CallerIdentity::Operator)
        .await
        .unwrap();
      assert_eq!(restored["restored"].as_array().map(Vec::len), Some(1));
    })
  });

  h.completion.recheck_close_requests(&manager.id, "owner-run").await.unwrap();
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");
  assert_eq!(
    task_closed_count(&h, &manager.id),
    1,
    "the stale saved request writes no second close"
  );
}

fn task_closed_count(h: &CompletionHarness, session_id: &str) -> usize {
  h.base
    .store
    .load_all_facts(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .count()
}

#[tokio::test]
async fn a_view_before_the_run_ends_closes_the_archive_at_the_run_end() {
  let h = CompletionHarness::new();
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "view-first").await.0, 202);

  h.base.store.mark_read(&manager.id).await.unwrap();
  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;

  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "archived");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_later_run_voids_a_pending_close_whatever_wakes_it() {
  // A user message, a server-generated status reminder (an agent message that the audit posts) and a scheduled trigger
  // each start a run that the close request does not own. The view that follows then leaves the session open, and the
  // newest turn decides again.
  for (label, event_type, actor) in [
    ("user message", event_types::USER, ACTOR_USER),
    ("status reminder", event_types::AGENT_MESSAGE, ACTOR_AGENT),
    ("scheduled trigger", event_types::SCHEDULED_TRIGGER, ACTOR_SYSTEM),
  ] {
    let h = CompletionHarness::new();
    use_run_starting_executor(&h);
    let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
    h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
    h.base.store.mark_unread(&manager.id).await.unwrap();
    assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "voided").await.0, 202, "{label}");
    h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;

    h.dispatcher
      .admit_input(&manager.id, event_type, "wake", actor, json!({"input_id": "wake-input"}))
      .await
      .unwrap();
    h.dispatcher.dispatch_pending(&manager.id).await.unwrap();
    let newest =
      h.base.store.newest_run_record_sync(&manager.id).unwrap().expect("the wake starts a run");
    assert_ne!(newest.id, "owner-run", "{label}");
    h.finish(&manager.id, &newest.id, RunOutcomeKind::Success).await;

    h.base.store.mark_read(&manager.id).await.unwrap();
    h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();
    assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open", "{label}");
  }
}

#[tokio::test]
async fn a_newer_run_that_finishes_first_voids_the_pending_close_at_the_owner_run_end() {
  // The view clears has_unread while the owner run is still live, and a newer run starts and finishes first. The
  // owner's run end then meets no blocker and a clear flag, so only the newest-run rule keeps the close from completing.
  let h = CompletionHarness::new();
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "overtaken").await.0, 202);
  h.base.store.mark_read(&manager.id).await.unwrap();
  h.register_record(live_run(&manager.id, "newer-run", RunKind::ManagerTurn)).await;
  h.finish(&manager.id, "newer-run", RunOutcomeKind::Success).await;

  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;

  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_child_report_before_the_view_keeps_the_session_open() {
  // The operator's archive of the child writes a report that waits for the manager's next turn, so no run follows it.
  // The next user message starts that turn. The manager's close then waits for a view that found a newer turn: the
  // request stays voided after the user opens the session.
  let h = CompletionHarness::new();
  use_run_starting_executor(&h);
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let manager =
    h.base.create_task("manager", Some(&root.id), TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "before-report").await.0, 202);
  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;
  // The child is opened after the archive: an archive cannot pass an open child, and the view has not come yet.
  let child = h.base.create_task("child", Some(&manager.id), TaskProfile::Manager, "Child").await;

  h.completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  h.dispatcher
    .admit_input(
      &manager.id,
      event_types::USER,
      "what changed?",
      ACTOR_USER,
      json!({"input_id": "next-input"}),
    )
    .await
    .unwrap();
  h.dispatcher.dispatch_pending(&manager.id).await.unwrap();
  let wake =
    h.base.store.newest_run_record_sync(&manager.id).unwrap().expect("the next input starts a run");
  assert_ne!(wake.id, "owner-run");
  h.finish(&manager.id, &wake.id, RunOutcomeKind::Success).await;

  h.base.store.mark_read(&manager.id).await.unwrap();
  h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();
  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "open");
}

/// A Slack thread session under `root_id`, with the origin field a thread session carries.
async fn create_slack_thread(h: &CompletionHarness, root_id: &str, request_id: &str) -> String {
  let node = h
    .base
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: Some(root_id.to_string()),
        profile: TaskProfile::Manager,
        task: Some(TaskSpec::default()),
        name: Some("Slack thread".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::from_iter([(
        "slack_origin".to_string(),
        json!({"team_id": "T", "channel_id": "C", "thread_ts": "1.0"}),
      )]),
    )
    .await
    .expect("thread task node is created");
  node.id
}

#[tokio::test]
async fn parent_approved_and_clean_thread_sessions_close_at_run_end_without_a_view() {
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let parent_approved = h
    .create_with_task(
      "parent-approved",
      Some(&root.id),
      TaskProfile::Manager,
      "Parent approved",
      TaskSpec {
        goal: "\n## Expected Outputs\n- (none)\n".to_string(),
        repo_path: None,
        base_branch: None,
        task_type: None,
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::Parent,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      },
    )
    .await;
  // A clean external-only turn marks nothing unread, so its thread closes at the run's end.
  let clean_thread = create_slack_thread(&h, &root.id, "slack-thread-clean").await;
  h.base.store.mark_unread(&parent_approved.id).await.unwrap();
  for session_id in [&parent_approved.id, &clean_thread] {
    h.register_record(live_run(session_id, "owner-run", RunKind::ManagerTurn)).await;
    let (status, body) = archive_from_run(&h, session_id, "owner-run", "run-end").await;
    assert_eq!(status, 202);
    assert_eq!(body["status"], "pending_run_finish");
    h.finish(session_id, "owner-run", RunOutcomeKind::Success).await;
    assert_eq!(h.base.store.task_state(session_id).unwrap(), "archived", "{session_id}");
  }
}

#[tokio::test]
async fn an_unread_thread_session_waits_for_the_user_view() {
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let thread = create_slack_thread(&h, &root.id, "slack-thread-unread").await;
  h.register_record(live_run(&thread, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&thread).await.unwrap();

  let (status, body) = archive_from_run(&h, &thread, "owner-run", "run-end").await;
  assert_eq!(status, 202);
  assert_eq!(body, json!({"archived": [], "pending": "closes when the user opens this session"}));
  h.finish(&thread, "owner-run", RunOutcomeKind::Success).await;
  assert_eq!(
    h.base.store.task_state(&thread).unwrap(),
    "open",
    "unread activity holds the archive"
  );

  h.base.store.mark_read(&thread).await.unwrap();
  h.completion.recheck_newest_close_requests(&thread).await.unwrap();
  assert_eq!(h.base.store.task_state(&thread).unwrap(), "archived");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_read_after_an_operator_close_leaves_the_task_archived() {
  let h = CompletionHarness::new();
  let manager = h.base.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  h.register_record(live_run(&manager.id, "owner-run", RunKind::ManagerTurn)).await;
  h.base.store.mark_unread(&manager.id).await.unwrap();
  assert_eq!(archive_from_run(&h, &manager.id, "owner-run", "superseded").await.0, 202);
  h.finish(&manager.id, "owner-run", RunOutcomeKind::Success).await;
  h.completion
    .archive_subtree(
      &manager.id,
      Some("operator-close"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();

  h.base.store.mark_read(&manager.id).await.unwrap();
  h.completion.recheck_newest_close_requests(&manager.id).await.unwrap();

  assert_eq!(h.base.store.task_state(&manager.id).unwrap(), "archived");
}

/// A closed task's automatic completion refuses from the facts it already folded, before the blocker check. That check
/// builds the home-wide task index on its first use, which a boot replay of a closed task's run must not pay.
#[tokio::test]
async fn automatic_completion_of_a_closed_task_refuses_without_building_the_task_index() {
  let h = CompletionHarness::new();
  let task = h
    .create_with_task(
      "closed-auto",
      None,
      TaskProfile::Worker,
      "Closed worker",
      TaskSpec {
        goal: "Closed worker task.".to_string(),
        repo_path: None,
        base_branch: None,
        task_type: Some(TaskType::QuickEdit),
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      },
    )
    .await;
  let run_dir = h.base.store.run_dir(&task.id, "work-run");
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("report.md"), "Worker completed.").unwrap();
  h.register_record(new_run(&task.id, "work-run")).await;
  // The finish closes the worker task through the automatic path, as a boot replay then finds it closed.
  h.finish(&task.id, "work-run", RunOutcomeKind::Success).await;
  assert_eq!(h.base.store.task_state(&task.id).unwrap(), "completed");
  let builds_before = h.base.store.task_tree_index_build_count();
  let result = h
    .completion
    .evaluate_automatic_completion(&task.id, "work-run", None, None, Some("second-close"), None)
    .await;
  assert!(
    matches!(result, Err(StoreError::Conflict(blockers)) if blockers == [format!("task {} is no longer open", task.id)])
  );
  assert_eq!(
    h.base.store.task_tree_index_build_count(),
    builds_before,
    "the refusal answers from the folded facts without the blocker check's index build"
  );
}

/// One pending trigger of `session_id`, created at 09:22:23 and due an hour later.
fn write_pending_trigger(h: &CompletionHarness, session_id: &str, label: &str) {
  let trigger = PendingTrigger {
    id: trigger_files::fresh_uuid(),
    session_id: session_id.to_string(),
    fire_at: UtcDateTime::parse("2026-11-19T10:22:23.055346Z").unwrap(),
    message: label.to_string(),
    created_at: UtcDateTime::parse("2026-11-19T09:22:23.056056Z").unwrap(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&h.base.store.session_dir(session_id), &trigger).unwrap();
}

/// A successful work run of `session_id` with a report, finished and followed up as a live run end is.
async fn finish_reported_run(h: &CompletionHarness, session_id: &str, run_id: &str) {
  let run_dir = h.base.store.run_dir(session_id, run_id);
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("report.md"), "Worker completed.").unwrap();
  register_run(&h.base, session_id, run_id).await;
  h.finish(session_id, run_id, RunOutcomeKind::Success).await;
  h.completion.after_run_finished(session_id, run_id).await.unwrap();
}

/// A worker that ends a run on a trigger of its own sends its parent nothing: the task stays open, the parent gets no
/// input and no turn, and the wait is readable from the worker's detail. Once the trigger is gone, the worker's next
/// run delivers its report, and that report starts the parent's turn.
#[tokio::test]
async fn pending_trigger_pause_sends_the_parent_nothing_and_the_later_report_wakes_it() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let task = TaskSpec {
    goal: "Worker task.\n\n## Expected Outputs\n- (none)\n".into(),
    ..TaskSpec::default()
  };
  let worker =
    h.create_with_task("worker", Some(&root.id), TaskProfile::Worker, "Worker", task).await;
  h.dispatcher.set_executor(Some(Arc::new(ScriptedExecutor::new(
    Arc::clone(&h.features.store),
    &h.dispatcher,
    vec![RunOutcomeKind::Success],
  ))));
  write_pending_trigger(&h, &worker.id, "synthetic ci gate");

  finish_reported_run(&h, &worker.id, "run-1").await;
  assert!(h.completion.pause_delivery(&worker.id, "run-1").unwrap().is_some());
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "open");
  let inputs = [event_types::AGENT_MESSAGE, event_types::CHILD_REPORT];
  let received = h.base.store.load_all_facts(&root.id).unwrap();
  assert!(
    !received.iter().any(|event| inputs.iter().any(|input| event["type"] == *input)),
    "{received:?}"
  );
  assert!(h.dispatcher.pending_inputs(&root.id).unwrap().is_empty());
  assert!(
    h.base.store.list_run_records_sync(&root.id).unwrap().is_empty(),
    "the pause starts no turn of the parent"
  );
  assert_eq!(h.base.store.session_detail(&worker.id).unwrap()["pending_trigger_count"], 1);

  fs::remove_dir_all(layout::triggers_dir(&h.base.store.session_dir(&worker.id))).unwrap();
  finish_reported_run(&h, &worker.id, "run-2").await;
  assert_eq!(h.base.store.task_state(&worker.id).unwrap(), "completed");
  let turns = h.base.store.list_run_records_sync(&root.id).unwrap();
  assert_eq!(turns.len(), 1, "the worker's report starts one turn of the parent");
  let report = h
    .base
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::CHILD_REPORT)
    .expect("the parent holds the worker's report");
  assert_eq!(turns[0].input_event_ids, [report["id"].as_str().unwrap()]);
}

#[tokio::test]
async fn unprocessed_input_pauses_delivery() {
  let h = CompletionHarness::new();
  let root = h.base.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = h.base.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  assert!(
    h.completion.pause_delivery(&worker.id, "run-1").unwrap().is_none(),
    "nothing pending, no pause"
  );
  let fields = json!({(event_types::FROM_SESSION): root.id});
  h.dispatcher
    .admit_input(&worker.id, event_types::AGENT_MESSAGE, "one more tweak", ACTOR_AGENT, fields)
    .await
    .unwrap();

  assert!(h.completion.pause_delivery(&worker.id, "run-1").unwrap().is_some());
}
