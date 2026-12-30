//! Review context, backend rotation, review delivery and recovery parity tests.
//!
//! The boot pass's launch steps lengthen the future that `Stack::start_with` awaits, and the
//! test bodies await it inline. The compiler's layout query for those bodies overflows the
//! default depth of 128.

#![recursion_limit = "256"]

#[allow(dead_code)]
mod process_guard;
mod recovery_support;

use charliebot_core::slot::QuotaBucketKey;
use charliebot_store::run_records::RunOutcome;
use charliebot_tasks::review::ReviewScope;
use charliebot_tasks::review::ReviewerBackendDecision;
use charliebot_tasks::test_support::recovery_support::result_script;
use serde_json::Map;
use std::collections::HashSet;
use std::fs;
use std::fs::Permissions;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use time::OffsetDateTime;

use anyhow::Context;
use charliebot_agents::backend_pool::{BackendPool, BackendRoute};
use charliebot_agents::model_pool::POOL_MEMBER_FIELD;
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_core::config::{CallClass, CallTarget, CharlieBotConfig, PoolConfig, PoolMember};
use charliebot_core::event_types;
use charliebot_core::repo_worktree_lock::{self, RepoWorktreeLock};
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, TaskType, UtcDateTime};
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::{PatchTask, TaskCaller, control_events};
use charliebot_tasks::conditions_check;
use charliebot_tasks::execution::RunEndPoint;
use charliebot_tasks::land::{
  LANDING_FILE_NAME, LandingRecord, STATE_CI_TIMEOUT, STATE_LANDED, STATE_REVIEW_NEEDED,
  read_landing_record,
};
use charliebot_tasks::review;
use charliebot_tasks::review_verdict::{CLEAN_LINE, MISSING_NOTE, blocked_form};
use process_guard::ProcessGroupGuard;
use recovery_support::{
  Stack, SyntheticRepo, script_option, script_option_without_image_reads, synthetic_run,
  task_spec_markdown,
};
use serde_json::{Value, json};

const ACCESS_KEY: &str = "synthetic-access-key";

/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// A pool over the quota ledger of a fresh home, which persists to it.
/// The instant the option's own quota bucket is out until, or `None` when the option is selectable now.
fn cooled_until(pool: &BackendPool, option: &str) -> Option<OffsetDateTime> {
  let key = QuotaBucketKey::Option { option_id: option.to_string() };
  pool.ledger().active(&key, UtcDateTime::now()).unwrap().map(|entry| entry.out_until.into_inner())
}

fn test_pool() -> BackendPool {
  let home = tempfile::tempdir().unwrap();
  let mut hooks = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut hooks)
    .expect("the memory entries reader registers");
  recovery_support::register_scripted_backend(&mut hooks).unwrap();
  BackendPool::new(
    Arc::new(hooks),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  )
}

/// `result_script` after one call of the configured model, a model notice, and one call of the substitute.
fn substituted_script(configured: &str, summary: &str) -> String {
  let call = |model: &str, id: &str| json!({"type": "assistant", "message": {"model": model, "id": id, "content": []}});
  let notice = json!({
    "type": event_types::MODEL_FALLBACK_NOTICE,
    event_types::CONFIGURED_MODEL: configured,
    event_types::SERVED_MODELS: ["substitute-model"],
  });
  let events = [call(configured, "m1"), notice, call("substitute-model", "m2")];
  let prints: Vec<String> =
    events.iter().map(|event| format!("printf '%s\\n' '{event}'; ")).collect();
  format!("{}{}", prints.concat(), result_script(summary))
}

/// The model line of a run that ran `substituted_script`.
fn substituted_line(configured: &str) -> String {
  format!(
    "Model: substitute-model answered 1 of 2 calls (50%) in place of {configured} in the work run."
  )
}

/// A script that answers its first call with `first` and each later call with `later`, counting its calls in
/// `control_dir`.
fn counted_result_script(control_dir: &Path, first: &str, later: &str) -> String {
  let control = control_dir.display();
  let event = |summary: &str| {
    serde_json::to_string(&json!({"type": "result", "subtype": "success", "result": summary}))
      .expect("JSON event serializes")
  };
  format!(
    "counter=0; if [ -f '{control}/count' ]; then counter=$(/bin/cat '{control}/count'); fi; counter=$((counter + 1)); \
     printf '%s' \"$counter\" > '{control}/count'; if [ \"$counter\" -eq 1 ]; then printf '%s\\n' '{}'; else printf \
     '%s\\n' '{}'; fi",
    event(first),
    event(later)
  )
}

/// A CLI whose balance is spent: one errored `result` event with the aigw line, then exit 1.
fn spent_quota_script() -> String {
  let event = json!({
    "type": "result",
    "subtype": "success",
    "is_error": true,
    "api_error_status": 402,
    "result": "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance",
  });
  format!(
    "printf '%s\\n' '{}'; exit 1",
    serde_json::to_string(&event).expect("JSON event serializes")
  )
}

fn gate_script(control_dir: &Path, summary: &str) -> String {
  let control = control_dir.display();
  let result =
    serde_json::to_string(&json!({"type": "result", "subtype": "success", "result": summary}))
      .expect("JSON event serializes");
  format!(
    "counter=0; if [ -f '{control}/count' ]; then counter=$(/bin/cat '{control}/count'); fi; counter=$((counter + 1)); printf '%s' \"$counter\" > '{control}/count'; touch '{control}/started-'\"$counter\"; while [ ! -e '{control}/release-'\"$counter\" ]; do /bin/sleep 0.01; done; printf '%s\\n' '{result}'"
  )
}

fn shared_gate_script(control_dir: &Path, summary: &str) -> String {
  let control = control_dir.display();
  let result =
    serde_json::to_string(&json!({"type": "result", "subtype": "success", "result": summary}))
      .expect("JSON event serializes");
  format!(
    "touch '{control}/started'; while [ ! -e '{control}/release' ]; do /bin/sleep 0.01; done; printf '%s\\n' '{result}'"
  )
}

fn gate_script_with_native_id(control_dir: &Path, summary: &str, native_id: &str) -> String {
  let init = serde_json::to_string(&json!({
    "type": "system",
    "subtype": "init",
    "session_id": native_id,
  }))
  .expect("native init event serializes");
  format!("printf '%s\\n' '{init}'; {}", gate_script(control_dir, summary))
}

fn first_n_gates_script(
  control_dir: &Path,
  summary: &str,
  native_id: Option<&str>,
  gates: usize,
) -> String {
  let control = control_dir.display();
  let result =
    serde_json::to_string(&json!({"type": "result", "subtype": "success", "result": summary}))
      .expect("JSON event serializes");
  let init = native_id
    .map(|native_id| {
      serde_json::to_string(&json!({"type": "system", "subtype": "init", "session_id": native_id}))
        .expect("native init event serializes")
    })
    .map(|event| format!("printf '%s\\n' '{event}'; "))
    .unwrap_or_default();
  format!(
    "counter=0; if [ -f '{control}/count' ]; then counter=$(/bin/cat '{control}/count'); fi; counter=$((counter + 1)); printf '%s' \"$counter\" > '{control}/count'; {init}if [ \"$counter\" -le {gates} ]; then touch '{control}/started-'\"$counter\"; while [ ! -e '{control}/release-'\"$counter\" ]; do /bin/sleep 0.01; done; fi; printf '%s\\n' '{result}'"
  )
}

fn gated_review_then_script(control_dir: &Path, follow_up: &str) -> String {
  let control = control_dir.display();
  let init = serde_json::to_string(
    &json!({"type": "system", "subtype": "init", "session_id": "review-native"}),
  )
  .expect("native init event serializes");
  let result = serde_json::to_string(
    &json!({"type": "result", "subtype": "success", "result": "review approved"}),
  )
  .expect("JSON event serializes");
  format!(
    "counter=0; if [ -f '{control}/count' ]; then counter=$(/bin/cat '{control}/count'); fi; counter=$((counter + 1)); printf '%s' \"$counter\" > '{control}/count'; if [ \"$counter\" -eq 1 ]; then printf '%s\\n' '{init}'; touch '{control}/started-1'; while [ ! -e '{control}/release-1' ]; do /bin/sleep 0.01; done; printf '%s\\n' '{result}'; else {follow_up}; fi"
  )
}

fn gated_review_then_failure_script(control_dir: &Path) -> String {
  gated_review_then_script(control_dir, "exit 1")
}

fn pending_trigger_path(stack: &Stack, session_id: &str) -> PathBuf {
  stack.store().session_dir(session_id).join("triggers").join("pending.json")
}

/// A pending trigger record as the trigger writer stores it, due in 2030, so the run's pause reads its label.
fn pending_trigger_record(session_id: &str) -> String {
  json!({
    "id": "pending",
    "session_id": session_id,
    "fire_at": "2030-01-01T00:00:00Z",
    "message": "pending trigger",
    "created_at": "2026-11-19T00:00:00Z",
    "status": "pending",
  })
  .to_string()
}

async fn wait_for_new_run(
  stack: &Stack,
  session_id: &str,
  existing_ids: &HashSet<String>,
  kind: RunKind,
) -> anyhow::Result<RunRecord> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if let Some(run) = stack
      .run_records(session_id)?
      .into_iter()
      .find(|run| run.kind == kind && !existing_ids.contains(&run.id))
    {
      return Ok(run);
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "session {session_id} did not register a new {kind:?} run"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

fn edit_task(goal: &str, repo: &Path) -> TaskSpec {
  TaskSpec {
    goal: goal.to_string(),
    repo_path: Some(repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::QuickEdit),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

fn set_access_key(stack: &Stack) -> anyhow::Result<()> {
  fs::write(stack.cfg.credentials_file(), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))?;
  Ok(())
}

fn implement_task(goal: &str, repo: Option<&Path>) -> TaskSpec {
  TaskSpec {
    goal: goal.to_string(),
    repo_path: repo.map(|path| path.to_string_lossy().into_owned()),
    base_branch: repo.map(|_| "main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
  let output = Command::new("git").arg("-C").arg(cwd).args(args).output()?;
  anyhow::ensure!(
    output.status.success(),
    "git {args:?} failed in {}: {}",
    cwd.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

async fn wait_for_run(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<RunOutcomeKind> {
  let deadline = Instant::now() + TEST_DEADLINE;
  let mut tracked = false;
  loop {
    let run = stack.store().read_run_sync(session_id, run_id)?.context("the run record exists")?;
    if !tracked && let Some(pid) = run.pid {
      guard.track(pid);
      tracked = true;
    }
    if let Some(outcome) = run_records::terminal_outcome(&stack.run_events(session_id)?, run_id)? {
      return Ok(outcome);
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "run {run_id} did not finish before the test deadline"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

/// The first review of *work_run_id*, read by its attempt-1 run id. A scan of the run records cannot name it: once
/// that review fails, its queued retry sorts first until the retry launches, because the record order puts a run
/// without `started_at` ahead of every launched run.
async fn wait_for_review(
  stack: &Stack,
  session_id: &str,
  work_run_id: &str,
) -> anyhow::Result<RunRecord> {
  let first_attempt = control_events::stable_run_id(session_id, &format!("review:{work_run_id}:1"));
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if let Some(run) = stack.store().read_run_sync(session_id, &first_attempt)? {
      return Ok(run);
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "work run {work_run_id} did not register its review"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

async fn wait_for_task_state(
  stack: &Stack,
  session_id: &str,
  expected: &str,
) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if stack.store().task_state(session_id)? == expected {
      return Ok(());
    }
    anyhow::ensure!(Instant::now() < deadline, "task {session_id} did not become {expected}");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

async fn wait_for_worktree_removed(path: &Path) -> anyhow::Result<()> {
  wait_for_removal(&[path]).await
}

async fn wait_for_removal(paths: &[&Path]) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while let Some(path) = paths.iter().find(|path| path.exists()) {
    anyhow::ensure!(
      Instant::now() < deadline,
      "delivered task worktree {} was not removed",
      path.display()
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

/// Waits for a removal to end and returns the repository's worktree lock, which the caller holds around its own add.
/// `git worktree remove` deletes the directory, then the registration, then an emptied `.git/worktrees/`, so an add
/// that starts once the first two are gone can lose its parent directory. The removal holds the lock until git exits.
async fn wait_for_worktree_unregistered(
  repo: &Path,
  worktree: &Path,
) -> anyhow::Result<RepoWorktreeLock> {
  let registration =
    repo.join(".git/worktrees").join(worktree.file_name().context("a worktree has a name")?);
  wait_for_removal(&[worktree, &registration]).await?;
  Ok(repo_worktree_lock::lock(repo).await?)
}

/// A scripted agent's gate marker appears when the agent starts; *awaited* names it in the timeout error.
async fn wait_for_file(path: &Path, awaited: &str) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while !path.exists() {
    anyhow::ensure!(
      Instant::now() < deadline,
      "{awaited} did not appear at {} before the test deadline",
      path.display()
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  Ok(())
}

async fn wait_for_run_kind(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  session_id: &str,
  kind: RunKind,
) -> anyhow::Result<RunRecord> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if let Some(run) = stack.run_records(session_id)?.into_iter().find(|run| run.kind == kind) {
      let _ = wait_for_run(stack, guard, session_id, &run.id).await?;
      return Ok(run);
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "session {session_id} did not launch a {kind:?} run"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

fn events_file(stack: &Stack, session_id: &str, run_id: &str) -> PathBuf {
  stack.store().run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME)
}

fn write_events(path: &Path, events: &[Value]) -> anyhow::Result<()> {
  let mut bytes = Vec::new();
  for event in events {
    bytes.extend(serde_json::to_vec(event)?);
    bytes.push(b'\n');
  }
  fs::write(path, bytes)?;
  Ok(())
}

fn child_reports(stack: &Stack, parent_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_events(parent_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::CHILD_REPORT))
      .map(|event| event.to_value())
      .collect(),
  )
}

/// The parent's child reports, polled until *count* arrive: the report dispatches after the run's
/// terminal fact, so reading it right after `wait_for_run` races under load.
async fn wait_for_child_reports(
  stack: &Stack,
  parent_id: &str,
  count: usize,
) -> anyhow::Result<Vec<Value>> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let reports = child_reports(stack, parent_id)?;
    if reports.len() >= count {
      return Ok(reports);
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "{count} child reports did not reach {parent_id} before the test deadline"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
}

async fn queue_and_launch_work(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  task_spec: &str,
) -> anyhow::Result<()> {
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(session_id, run_id, RunKind::Work)
  };
  stack.register_with_task_spec(record, task_spec).await?;
  stack.adapter.launch(session_id, run_id)?;
  Ok(())
}

async fn claimed_agent_message(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
  content: &str,
) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(manager_id, event_types::USER, "Start the delegated task.", "user", json!({}))
    .await?;
  let event = stack
    .dispatch
    .admit_input(
      worker_id,
      event_types::AGENT_MESSAGE,
      content,
      "agent",
      json!({"from_session": manager_id, "from_session_name": "Synthetic manager"}),
    )
    .await?;
  Ok(event["id"].as_str().context("agent message has an id")?.to_string())
}

async fn claim_context_prompt(claims: &[Option<&str>]) -> anyhow::Result<String> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("adjusted")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("rename config", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-claims";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  let guard = ProcessGroupGuard::new();
  let mut claimed = Vec::new();
  let indexed_claims = claims.iter().enumerate();
  for (index, content) in indexed_claims {
    let input_event_ids = match content {
      Some(content) => vec![claimed_agent_message(&stack, &manager.id, &worker.id, content).await?],
      None => Vec::new(),
    };
    let run_id = format!("run-work-{}", index + 1);
    let mut record = RunRecord {
      backend: Some("fake".to_string()),
      model: Some("fake-model".to_string()),
      input_event_ids,
      repo_path: Some(repo.repo.to_string_lossy().into_owned()),
      base_branch: Some("main".to_string()),
      branch_name: Some(branch.to_string()),
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      ..synthetic_run(&worker.id, &run_id, RunKind::Work)
    };
    if index + 1 < claims.len() {
      record.started_at = Some(UtcDateTime::parse(&format!("2026-01-0{}T00:00:00Z", index + 1))?);
      stack.register_with_task_spec(record, "rename config").await?;
      claimed.push(run_id);
      continue;
    }
    stack.register_with_task_spec(record, "rename config").await?;
    stack.adapter.launch(&worker.id, &run_id)?;
    assert_eq!(wait_for_run(&stack, &guard, &worker.id, &run_id).await?, RunOutcomeKind::Success);
    claimed.push(run_id);
  }
  let work_run_id = claimed.last().context("at least one claimed message is supplied")?;
  let review_run = wait_for_review(&stack, &worker.id, work_run_id).await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  Ok(fs::read_to_string(
    stack.store().run_dir(&worker.id, &review_run.id).join("launch_prompt.md"),
  )?)
}

#[tokio::test]
async fn review_context_falls_back_to_assistant_text() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let path = dir.path().join("events.jsonl");
  write_events(
    &path,
    &[
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"Done. Commit abcdef."}]}}),
      json!({"type":"result","result":""}),
    ],
  )?;
  assert_eq!(
    review::extract_review_context("session", "run", &path).await.as_deref(),
    Some("Done. Commit abcdef.")
  );
  Ok(())
}

#[tokio::test]
async fn review_context_uses_result_text_as_worker_summary() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let path = dir.path().join("events.jsonl");
  write_events(&path, &[json!({"type":"result","result":"All done."})])?;
  assert_eq!(
    review::extract_review_context("session", "run", &path).await.as_deref(),
    Some("All done.")
  );
  Ok(())
}

#[tokio::test]
async fn review_context_prefers_the_newest_assistant_summary() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let path = dir.path().join("events.jsonl");
  write_events(
    &path,
    &[
      json!({"type":"result","result":"older result text"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"newest words"}]}}),
    ],
  )?;
  assert_eq!(
    review::extract_review_context("session", "run", &path).await.as_deref(),
    Some("newest words")
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_context_skips_malformed_tail_lines() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let path = dir.path().join("events.jsonl");
  fs::write(
    &path,
    "{\"type\":\"result\",\"result\":\"Worker did X successfully.\"}\n\n{broken json\n",
  )?;
  assert_eq!(
    review::extract_review_context("session", "run", &path).await.as_deref(),
    Some("Worker did X successfully.")
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn reviewer_prefers_a_member_the_worker_node_has_not_used() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", "exit 0"),
      script_option("fake2", "exit 0"),
      script_option("fake3", "exit 0"),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  let pool = test_pool();
  let used = HashSet::from(["fake2".to_string()]);
  let selection = review::select_reviewer_backend(
    &stack.cfg,
    &pool.selector(&stack.cfg),
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &[],
      used_backends: &used,
      earlier_review_models: &[],
    },
  )?;
  assert!(matches!(
    selection,
    ReviewerBackendDecision::Selected((backend, Some(model), _)) if backend == "fake3" && model == "fake3-model"
  ));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn reviewer_uses_the_writer_when_it_is_the_only_selectable_pool_member() -> anyhow::Result<()>
{
  let stack = Stack::start_with(
    vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  let pool = test_pool();
  pool
    .record_member_failure(
      &*stack.features.config.get()?,
      "fake2",
      event_types::QUOTA_REASON_QUOTA_ERROR,
      "synthetic quota error",
      None,
    )
    .unwrap();
  let used = HashSet::from(["fake".to_string()]);
  let selection = review::select_reviewer_backend(
    &stack.cfg,
    &pool.selector(&stack.cfg),
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &[],
      used_backends: &used,
      earlier_review_models: &[],
    },
  )?;
  assert!(matches!(
    selection,
    ReviewerBackendDecision::Selected((backend, Some(model), _)) if backend == "fake" && model == "fake-model"
  ));

  let tried = vec!["fake".to_string()];
  let unavailable = review::select_reviewer_backend(
    &stack.cfg,
    &pool.selector(&stack.cfg),
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &tried,
      used_backends: &HashSet::from(["fake".to_string(), "fake2".to_string()]),
      earlier_review_models: &[],
    },
  )?;
  let ReviewerBackendDecision::Unavailable { reason } = unavailable else {
    anyhow::bail!("a failed reviewer remained selectable")
  };
  assert!(reason.contains("- fake: failed reviewer (writer backend)"), "{reason}");
  assert!(reason.contains("- fake2: quota_error"), "{reason}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn check_without_used_members_keeps_the_session_backend_fallback() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")],
    vec!["fake2".to_string()],
  )
  .await?;
  let pool = test_pool();
  let tried = vec!["fake2".to_string()];
  let selector = pool.selector(&stack.cfg);
  let selection = review::select_checker_backend(
    &stack.cfg,
    &selector,
    CallClass::Verify,
    false,
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &tried,
      used_backends: &HashSet::new(),
      earlier_review_models: &[],
    },
  )?;
  assert_eq!(
    selection,
    Some((
      "fake".to_string(),
      Some("fake-model".to_string()),
      vec!["fake2".to_string(), "fake".to_string()]
    ))
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_empty_review_pool_uses_the_writer_once() -> anyhow::Result<()> {
  let stack = Stack::start_with(vec![script_option("fake", "exit 0")], Vec::new()).await?;
  let pool = test_pool();
  let selector = pool.selector(&stack.cfg);
  let ReviewerBackendDecision::Selected(first) = review::select_reviewer_backend(
    &stack.cfg,
    &selector,
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &[],
      used_backends: &HashSet::new(),
      earlier_review_models: &[],
    },
  )?
  else {
    anyhow::bail!("the available writer backend was not selected")
  };
  let ReviewerBackendDecision::Unavailable { reason } = review::select_reviewer_backend(
    &stack.cfg,
    &selector,
    ReviewScope {
      route: None,
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &first.2,
      used_backends: &HashSet::from(["fake".to_string()]),
      earlier_review_models: &[],
    },
  )?
  else {
    anyhow::bail!("the failed reviewer was selected again")
  };
  assert_eq!(first.0, "fake");
  assert!(reason.contains("- fake: failed reviewer (writer backend)"), "{reason}");
  Ok(())
}

/// With `calls.review` unset, a route whose members are all used leaves no routed reviewer: the review runs on the
/// worker's backend, as it does with no route at all.
#[tokio::test]
#[ignore = "integration"]
async fn exhausted_route_falls_back_to_the_worker_backend() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")],
    Vec::new(),
  )
  .await?;
  let pool = test_pool();
  let selector = pool.selector(&stack.cfg);
  let route =
    BackendRoute { backends: vec!["fake2".to_string()], reason: "review route".to_string() };
  let selection = review::select_reviewer_backend(
    &stack.cfg,
    &selector,
    ReviewScope {
      route: Some(&route),
      worker_backend: "fake",
      worker_model: Some("fake-model"),
      tried_backends: &[],
      used_backends: &HashSet::from(["fake2".to_string()]),
      earlier_review_models: &[],
    },
  )?;
  assert!(matches!(
    selection,
    ReviewerBackendDecision::Selected((backend, Some(model), _)) if backend == "fake" && model == "fake-model"
  ));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_route_model_and_singleton_pool_select_the_same_backend() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")],
    vec!["fake".to_string()],
  )
  .await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.calls = [(CallClass::Review, CallTarget::Session)].into_iter().collect();
  let pool = test_pool();
  let selector = pool.selector(&cfg);
  let model_route =
    BackendRoute { backends: vec!["fake".to_string()], reason: "review route".to_string() };
  let pool_route =
    BackendRoute { backends: vec!["pool".to_string()], reason: "review route".to_string() };
  let used = HashSet::new();
  let model = review::select_reviewer_backend(
    &cfg,
    &selector,
    ReviewScope {
      route: Some(&model_route),
      worker_backend: "fake2",
      worker_model: Some("fake2-model"),
      tried_backends: &[],
      used_backends: &used,
      earlier_review_models: &[],
    },
  )?;
  let pool = review::select_reviewer_backend(
    &cfg,
    &selector,
    ReviewScope {
      route: Some(&pool_route),
      worker_backend: "fake2",
      worker_model: Some("fake2-model"),
      tried_backends: &[],
      used_backends: &used,
      earlier_review_models: &[],
    },
  )?;
  let mut direct_cfg = cfg.clone();
  direct_cfg.backends.calls =
    [(CallClass::Review, CallTarget::Backend("fake".to_string()))].into_iter().collect();
  let direct = review::select_reviewer_backend(
    &direct_cfg,
    &selector,
    ReviewScope {
      route: None,
      worker_backend: "fake2",
      worker_model: Some("fake2-model"),
      tried_backends: &[],
      used_backends: &used,
      earlier_review_models: &[],
    },
  )?;

  assert!(matches!(model, ReviewerBackendDecision::Selected(_)));
  assert_eq!(model, pool);
  assert_eq!(direct, model);
  assert_eq!(
    model,
    ReviewerBackendDecision::Selected((
      "fake".to_string(),
      Some("fake-model".to_string()),
      vec!["fake".to_string()]
    ))
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn repo_review_context_carries_the_delegated_spec() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let spec = TaskSpec {
    goal: "rename the config key; the legacy key still loads".to_string(),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(spec)).await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "rename the config key").await?;
  let outcome = wait_for_run(&stack, &guard, &worker.id, "run-work").await?;
  assert_eq!(
    outcome,
    RunOutcomeKind::Success,
    "run-work ended {outcome:?}: {:?}",
    stack.store().read_run_sync(&worker.id, "run-work")?
  );
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(review_run.work_commits, Some(0));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  let prompt =
    fs::read_to_string(stack.store().run_dir(&worker.id, &review_run.id).join("launch_prompt.md"))?;
  assert!(prompt.contains("the legacy key still loads"), "{prompt}");
  assert!(prompt.contains("**Task spec:**"), "{prompt}");
  assert!(
    prompt.contains("The work run delivered no commit, so this run only verifies."),
    "{prompt}"
  );
  assert!(
    prompt.contains("Do not write the missing change; make no commit, no push and no landing."),
    "{prompt}"
  );
  assert!(!prompt.contains("If you find issues, fix them"), "{prompt}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn repo_review_context_refuses_a_task_with_an_empty_goal() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![script_option("fake", &result_script("implemented")), script_option("fake2", "exit 0")],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  repo.add_worktree(&repo.repo.join("synthetic-worktree"), "charliebot/task-empty-goal")?;
  // The store refuses a new worker with an empty goal, so this fixture is a legacy session: created with a goal and
  // then written back without one, the state a session from before the refusal can still hold.
  let worker = stack
    .node(
      "worker",
      None,
      TaskProfile::Worker,
      Some(implement_task("legacy goal", Some(&repo.repo))),
    )
    .await?;
  let mut meta =
    stack.store().read_metadata_fresh(&worker.id)?.expect("the worker session is recorded");
  if let Some(task) = meta.task.as_mut() {
    task.goal = String::new();
  }
  fs::write(
    stack.store().metadata_path(&worker.id),
    meta.to_json_string(&stack.features.hooks.metadata_slots(), true),
  )?;
  stack.store().invalidate_cache(&worker.id);
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some("charliebot/task-empty-goal".to_string()),
    worktree_path: Some(repo.repo.join("synthetic-worktree").to_string_lossy().into_owned()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, "").await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  stack.node_pass(&worker.id).await?;
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  let guard = ProcessGroupGuard::new();
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Failed
  );
  let events = fs::read_to_string(events_file(&stack, &worker.id, &review_run.id))?;
  assert!(events.contains("review has no task spec: the task record's goal is empty"), "{events}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_context_without_claimed_inputs_goes_from_spec_to_summary() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("renamed")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node(
      "worker",
      None,
      TaskProfile::Worker,
      Some(implement_task("rename config", Some(&repo.repo))),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "rename config").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  let prompt =
    fs::read_to_string(stack.store().run_dir(&worker.id, &review_run.id).join("launch_prompt.md"))?;
  assert!(
    prompt.contains("**Task spec:**\nrename config\n**Worker summary:** renamed"),
    "{prompt}"
  );
  assert!(!prompt.contains("Later Messages"), "{prompt}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_context_lists_the_message_claimed_by_the_second_work_run() -> anyhow::Result<()> {
  let prompt = claim_context_prompt(&[None, Some("Second run's delegated instruction.")]).await?;
  assert!(
    prompt
      .contains("**Later Messages:**\n[Message from session Synthetic manager] Second run's delegated instruction."),
    "{prompt}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_context_lists_claimed_messages_in_work_run_order() -> anyhow::Result<()> {
  let prompt = claim_context_prompt(&[
    Some("First claimed instruction."),
    Some("Second claimed instruction."),
  ])
  .await?;
  let first = prompt
    .find("[Message from session Synthetic manager] First claimed instruction.")
    .context("first claim")?;
  let second = prompt
    .find("[Message from session Synthetic manager] Second claimed instruction.")
    .context("second claim")?;
  assert!(first < second, "{prompt}");
  Ok(())
}

// The review launch delivers snapshot bytes and task context.
#[tokio::test]
#[ignore = "integration"]
async fn review_launch_builds_its_task_context_and_managed_snapshot() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("worker done")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("ship it", Some(&repo.repo))))
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "ship it").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(review_run.kind, RunKind::Review);
  assert_eq!(review_run.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(review_run.backend.as_deref(), Some("fake2"));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  let prompt =
    fs::read_to_string(stack.store().run_dir(&worker.id, &review_run.id).join("launch_prompt.md"))?;
  assert!(prompt.contains("**Task spec:**\nship it"), "{prompt}");
  assert!(prompt.contains("worker done"), "{prompt}");
  assert!(prompt.contains("Review the changes: `git diff origin/main..."), "{prompt}");
  let snapshot: Value = serde_json::from_slice(&fs::read(
    stack.store().run_dir(&worker.id, &review_run.id).join("prompt_snapshot.json"),
  )?)?;
  let instruction_text = snapshot["blocks"]
    .as_array()
    .context("review snapshot has blocks")?
    .iter()
    .filter_map(|block| block["text"].as_str())
    .collect::<Vec<_>>()
    .join("\n\n");
  assert!(instruction_text.contains("## Code Review"), "{instruction_text}");
  assert!(instruction_text.contains("**Commit rule**:"), "{instruction_text}");
  Ok(())
}

/// The review that the server queues for a moved head reads that head and carries no conversation of the earlier review
/// whose landing recorded the head as `review-needed`.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_queued_for_a_moved_head_names_the_head_and_carries_no_earlier_review()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("worker done")),
      script_option("fake2", &result_script("review ok")),
      script_option("fake3", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("ship it", Some(&repo.repo))))
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "ship it").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let earlier = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &earlier.id).await?, RunOutcomeKind::Success);
  // The earlier review's landing found the head moved to a change it did not read, and recorded that head.
  let moved_head = "b".repeat(40);
  write_review_needed_record(&stack, &worker.id, &moved_head)?;
  // The queued review takes a backend the earlier review did not use, as the reviewer selection does.
  let queued_backend = if earlier.backend.as_deref() == Some("fake2") { "fake3" } else { "fake2" };
  let work =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("the work run is recorded")?;
  let queued_id = control_events::stable_run_id(&worker.id, "review:run-work:2");
  let queued = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    backend: Some(queued_backend.to_string()),
    model: Some("fake-model".to_string()),
    repo_path: work.repo_path.clone(),
    base_branch: work.base_branch.clone(),
    branch_name: work.branch_name.clone(),
    worktree_path: work.worktree_path.clone(),
    work_commits: Some(1),
    review_start_sha: Some(moved_head.clone()),
    ..synthetic_run(&worker.id, &queued_id, RunKind::Review)
  };
  stack.register(queued).await?;
  stack.adapter.launch(&worker.id, &queued_id)?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &queued_id).await?, RunOutcomeKind::Success);
  let prompt =
    fs::read_to_string(stack.store().run_dir(&worker.id, &queued_id).join("launch_prompt.md"))?;
  assert!(prompt.contains(&moved_head), "the queued review names the head it reads: {prompt}");
  assert!(
    !prompt.contains(&earlier.id),
    "the queued review carries no run of the earlier review: {prompt}"
  );
  Ok(())
}

/// The reviewer follows the worker's route and skips the backend that ran the work, while `calls.review` is unset.
#[tokio::test]
#[ignore = "integration"]
async fn reviewer_reuses_the_worker_route_and_avoids_its_backend() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("worker done")),
      script_option("fake2", &result_script("pool reviewer")),
      script_option("fake3", &result_script("route reviewer")),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  let mut cfg = stack.cfg.as_ref().clone();
  cfg.backends.calls = Default::default();
  stack.replace_config(cfg)?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node(
      "routed-worker",
      None,
      TaskProfile::Worker,
      Some(implement_task("ship it", Some(&repo.repo))),
    )
    .await?;
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .update_task_slot_fields_locked(
      &guard,
      &worker.id,
      charliebot_agents::backend_pool::METADATA_OWNER,
      Map::from_iter([(
        "route".to_string(),
        serde_json::to_value(BackendRoute {
          backends: vec!["fake3".to_string(), "fake2".to_string()],
          reason: "review route".to_string(),
        })?,
      )]),
    )
    .await?;
  drop(guard);

  let process_guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-routed-work", "ship it").await?;
  assert_eq!(
    wait_for_run(&stack, &process_guard, &worker.id, "run-routed-work").await?,
    RunOutcomeKind::Success
  );
  let review_run = wait_for_review(&stack, &worker.id, "run-routed-work").await?;
  assert_eq!(review_run.backend.as_deref(), Some("fake3"));
  assert_eq!(
    wait_for_run(&stack, &process_guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  Ok(())
}

/// An explicit review pool takes precedence over the worker route and prefers its selectable non-writer member.
#[tokio::test]
#[ignore = "integration"]
async fn an_explicit_review_pool_precedes_the_worker_route_fallback() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("worker done")),
      script_option("fake2", &result_script("pool reviewer")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node(
      "avoided-worker",
      None,
      TaskProfile::Worker,
      Some(implement_task("ship it", Some(&repo.repo))),
    )
    .await?;
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .update_task_slot_fields_locked(
      &guard,
      &worker.id,
      charliebot_agents::backend_pool::METADATA_OWNER,
      Map::from_iter([(
        "route".to_string(),
        serde_json::to_value(BackendRoute {
          backends: vec!["fake".to_string()],
          reason: "design p=0.9".to_string(),
        })?,
      )]),
    )
    .await?;
  drop(guard);

  queue_and_launch_work(&stack, &worker.id, "run-avoided-work", "ship it").await?;
  let review_run = wait_for_review(&stack, &worker.id, "run-avoided-work").await?;
  assert_eq!(review_run.backend.as_deref(), Some("fake2"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn implement_delivery_requires_review_and_real_landing() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &gate_script(control.path(), "implemented")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  list_verdict_check(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  land_gated_work(&stack, &worker.id, "run-work", &repo, control.path()).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("automatic completion writes task_closed")?;
  let refs = close["result_refs"].as_array().context("completion carries result refs")?;
  assert!(refs.iter().any(|value| value.as_str() == Some("run:run-work")));
  assert!(refs.iter().any(|value| value.as_str().is_some_and(|value| value.starts_with("spec:"))));
  assert!(
    refs.iter().any(|value| value.as_str() == Some(format!("review:{}", review_run.id).as_str()))
  );
  assert!(
    refs
      .iter()
      .any(|value| value.as_str().is_some_and(|value| value.starts_with("landed:origin/main@")))
  );
  let work =
    stack.store().read_run_sync(&worker.id, "run-work")?.expect("work run remains recorded");
  wait_for_worktree_removed(Path::new(
    work.worktree_path.as_deref().context("work run has a worktree")?,
  ))
  .await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "completed");
  // Neither the work run nor the review of a task with a repository is asked for a verdict.
  let checks = stack.run_event_values(&worker.id)?;
  assert!(checks.iter().any(|event| event["type"] == event_types::TURN_HOOKS));
  assert!(checks.iter().all(|event| event["results"][0]["result"] != "block"), "{checks:?}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn kept_worktree_releases_its_branch_at_task_end() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &gate_script(control.path(), "implemented")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let mut task = implement_task("add marker", Some(&repo.repo));
  task.keep_worktree = true;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  land_gated_work(&stack, &worker.id, "run-work", &repo, control.path()).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let work =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("work run is recorded")?;
  let worktree = PathBuf::from(work.worktree_path.as_deref().context("work run has a worktree")?);
  let branch = work.branch_name.clone().context("work run has a branch")?;
  let commit = git(&worktree, &["rev-parse", "HEAD"])?;
  let status = git(&worktree, &["status", "--porcelain"])?;
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_detached_head(&worktree).await?;

  assert!(worktree.is_dir(), "a kept worktree stays in place");
  assert_eq!(git(&worktree, &["rev-parse", "HEAD"])?, commit);
  assert_eq!(git(&worktree, &["status", "--porcelain"])?, status);
  git(&repo.repo, &["branch", "-f", &branch, "main"])?;
  Ok(())
}

/// Waits until the worktree's HEAD is detached, which task-end cleanup does after the task closes.
async fn wait_for_detached_head(worktree: &Path) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"])? != "HEAD" {
    anyhow::ensure!(
      Instant::now() < deadline,
      "kept worktree {} stayed on its branch",
      worktree.display()
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn repo_less_implement_delivers_after_review_passes() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &result_script("review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .unwrap();
  assert!(
    close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str() == Some(format!("review:{}", review_run.id).as_str()))
  );
  assert!(
    !close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str().is_some_and(|value| value.starts_with("landed:")))
  );
  assert_eq!(child_reports(&stack, &manager.id)?[0]["outcome"], "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn repo_less_implement_review_failure_takes_the_failure_report() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &substituted_script("fake-model", "implemented")),
      script_option("fake2", "exit 1"),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let pool = Arc::clone(&stack.pool);
  pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake",
    event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Failed
  );
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert!(summary.starts_with(&substituted_line("fake-model")), "{summary}");
  assert!(summary.contains("failed and no reviewer backend is selectable"), "{summary}");
  assert!(summary.contains("- fake2: failed reviewer"), "{summary}");
  assert!(summary.contains("- fake: writer backend; quota_error"), "{summary}");
  assert_eq!(
    stack.run_records(&worker.id)?.iter().filter(|run| run.kind == RunKind::Review).count(),
    1
  );
  Ok(())
}

/// Acceptance B1, first review: `calls.review` names one model, and the first review of a work run runs on it and spends
/// its quota. The report stays `blocked`, and its summary names that model with its recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn a_single_model_first_review_that_runs_out_blocks_and_names_its_recovery_time()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &spent_quota_script()),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.calls =
    [(CallClass::Review, CallTarget::Backend("fake2".to_string()))].into_iter().collect();
  stack.replace_config(cfg)?;
  stack.dispatch.set_executor(None);
  let pool = Arc::clone(&stack.pool);
  pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake",
    event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(review_run.backend.as_deref(), Some("fake2"));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Failed
  );
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert!(summary.contains("failed and no reviewer backend is selectable"), "{summary}");
  assert!(summary.contains("- fake2: failed reviewer; quota_error, recovers at"), "{summary}");
  assert!(summary.contains("- fake: writer backend; quota_error, recovers at"), "{summary}");
  Ok(())
}

/// A review that ends on its member's spent quota records that member out, and the review moves to the next reviewer as
/// a failed review does.
#[tokio::test]
#[ignore = "integration"]
async fn review_ending_on_a_spent_quota_moves_to_the_next_reviewer() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &gate_script(control.path(), "implemented")),
      script_option("fake2", &spent_quota_script()),
      script_option("fake3", &result_script("review retry ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  land_gated_work(&stack, &worker.id, "run-work", &repo, control.path()).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(first_review.backend.as_deref(), Some("fake2"));
  assert_eq!(first_review.work_commits, Some(1));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Failed
  );
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &first_review.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("This chain has 2 of 2 fix rounds left"), "{prompt}");
  assert!(prompt.contains("11. This step is the review's delivery"), "{prompt}");
  let pool = Arc::clone(&stack.pool);
  assert!(cooled_until(&pool, "fake2").is_some(), "the reviewer that spent its quota cools");

  let retry = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from([first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(retry.work_commits, first_review.work_commits);
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn successful_worker_uses_the_writer_when_it_is_the_only_selectable_reviewer()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option("fake", &result_script("implemented")), script_option("fake2", "exit 0")],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let pool = Arc::clone(&stack.pool);
  pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake2",
    event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(review_run.backend.as_deref(), Some("fake"));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  assert!(child_reports(&stack, &manager.id)?.iter().all(|report| report["outcome"] != "blocked"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn failed_review_with_a_queued_retry_reports_nothing_and_stays_open() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &gate_script(control.path(), "implemented")),
      script_option("fake2", "exit 1"),
      script_option("fake3", &shared_gate_script(control.path(), "review retry ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  land_gated_work(&stack, &worker.id, "run-work", &repo, control.path()).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Failed
  );
  let retry = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from([first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  wait_for_file(&control.path().join("started"), "the retry review's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  assert!(child_reports(&stack, &manager.id)?.is_empty());
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  fs::write(control.path().join("release"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn input_during_review_pauses_landing_and_continues_review() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gate_script_with_native_id(control.path(), "review approved", "review-native"),
      ),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "Start the delegated task.", "user", json!({}))
    .await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(first_review.backend.as_deref(), Some("fake2"));
  assert_eq!(first_review.model.as_deref(), Some("fake2-model"));
  assert_eq!(first_review.work_commits, Some(0));
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  let admitted = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::AGENT_MESSAGE,
      "one more tweak",
      "agent",
      json!({"from_session": manager.id, "from_session_name": "Synthetic manager"}),
    )
    .await?;
  let worktree = stack
    .store()
    .read_run_sync(&worker.id, "run-work")?
    .and_then(|run| run.worktree_path)
    .context("work run has a worktree")?;
  git(Path::new(&worktree), &["commit", "--allow-empty", "-m", "unlanded synthetic change"])?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  let second_review = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from([first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &second_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  assert_eq!(second_review.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(second_review.backend.as_deref(), Some("fake2"));
  assert_eq!(second_review.model.as_deref(), Some("fake2-model"));
  assert_eq!(
    second_review.work_commits,
    Some(0),
    "the continuation copies the first count after the branch changes"
  );
  assert_eq!(
    second_review.input_event_ids,
    [admitted["id"].as_str().context("input has id")?.to_string()]
  );
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &second_review.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("one more tweak"), "{prompt}");
  stack.dispatch.set_executor(None);
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &second_review.id).await?,
    RunOutcomeKind::Success
  );
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let reports = child_reports(&stack, &manager.id)?;
    if reports
      .iter()
      .any(|report| report["summary"].as_str().unwrap_or_default().contains("review"))
      && stack.store().task_state(&worker.id)? == "archived"
    {
      break;
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "review continuation did not report its failed landing"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  assert!(
    reports[0]["summary"].as_str().unwrap_or_default().contains("ended without landing work run")
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn input_during_work_pauses_and_continues_the_node_backend_conversation() -> anyhow::Result<()>
{
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option(
        "fake",
        &gate_script_with_native_id(control.path(), "work done", "work-native"),
      ),
      script_option("fake2", &result_script("review approved")),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", None)),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, "run-work")?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  let admitted = claimed_agent_message(&stack, &manager.id, &worker.id, "one more thing").await?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_run =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("work run is recorded")?;
  assert_eq!(first_run.native_session_id.as_deref(), Some("work-native"));

  let continuation =
    wait_for_new_run(&stack, &worker.id, &HashSet::from(["run-work".to_string()]), RunKind::Work)
      .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &continuation.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert_eq!(continuation.kind, RunKind::Work);
  assert_eq!(
    (continuation.backend.as_deref(), continuation.model.as_deref()),
    (Some("fake"), Some("fake-model"))
  );
  assert_eq!(continuation.input_event_ids, [admitted]);
  assert!(stack.run_records(&worker.id)?.iter().all(|run| run.kind != RunKind::Review));
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &continuation.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("one more thing"), "{prompt}");
  assert!(!prompt.contains("add marker"), "{prompt}");
  stack.dispatch.set_executor(None);
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Success
  );
  let review_run = wait_for_review(&stack, &worker.id, &continuation.id).await?;
  assert_eq!(review_run.backend.as_deref(), Some("fake2"));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn changed_prompt_hash_at_work_continuation_starts_a_fresh_context() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option(
        "fake",
        &first_n_gates_script(control.path(), "work done", Some("work-native"), 2),
      ),
      script_option("fake2", &result_script("review approved")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, "run-work")?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  claimed_agent_message(&stack, &manager.id, &worker.id, "keep going").await?;
  stack
    .store()
    .patch_task(
      &worker.id,
      PatchTask {
        name: None,
        task_parent_id: None,
        profile: None,
        task: None,
        subtree_prompt: None,
        node_prompt: Some(Some("changed rule".to_string())),
        approver: None,
      },
      TaskCaller::Operator,
      &*stack.dispatch,
    )
    .await?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);

  let continuation =
    wait_for_new_run(&stack, &worker.id, &HashSet::from(["run-work".to_string()]), RunKind::Work)
      .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &continuation.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  let first =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("first work run is recorded")?;
  assert_eq!(continuation.worktree_path, first.worktree_path);
  assert_eq!(continuation.branch_name, first.branch_name);
  assert_eq!(continuation.input_event_ids.len(), 1);
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &continuation.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("add marker"), "{prompt}");
  assert!(prompt.contains("keep going"), "{prompt}");
  assert!(prompt.contains("managed instructions or sources changed"), "{prompt}");
  assert!(
    prompt.contains(&stack.store().run_dir(&worker.id, "run-work").display().to_string()),
    "{prompt}"
  );
  // A worker's note carries neither the status Goal line nor the child-task list.
  assert!(!prompt.contains("status Goal"), "{prompt}");
  assert!(!prompt.contains("session tree --root"), "{prompt}");
  let first_snapshot: Value = serde_json::from_slice(&fs::read(
    stack.store().run_dir(&worker.id, "run-work").join("prompt_snapshot.json"),
  )?)?;
  let continuation_snapshot: Value = serde_json::from_slice(&fs::read(
    stack.store().run_dir(&worker.id, &continuation.id).join("prompt_snapshot.json"),
  )?)?;
  assert_ne!(first_snapshot["prompt_hash"], continuation_snapshot["prompt_hash"]);
  stack.dispatch.set_executor(None);
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Success
  );
  let review = wait_for_review(&stack, &worker.id, &continuation.id).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn work_continuation_without_native_id_starts_a_fresh_context() -> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &first_n_gates_script(control.path(), "work done", None, 2)),
      script_option("fake2", &result_script("review approved")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", None)),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, "run-work")?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  claimed_agent_message(&stack, &manager.id, &worker.id, "keep going").await?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("first work run is recorded")?;
  assert!(first.native_session_id.is_none());

  let continuation =
    wait_for_new_run(&stack, &worker.id, &HashSet::from(["run-work".to_string()]), RunKind::Work)
      .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &continuation.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &continuation.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("previous run recorded no native conversation id"), "{prompt}");
  assert!(prompt.contains("keep going"), "{prompt}");
  stack.dispatch.set_executor(None);
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Success
  );
  let review = wait_for_review(&stack, &worker.id, &continuation.id).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn implement_work_with_pending_trigger_pauses_then_continues_and_delivers()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option(
        "fake",
        &gate_script_with_native_id(control.path(), "work done", "work-native"),
      ),
      script_option("fake2", &result_script("review approved")),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, "run-work")?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  stack.node_pass(&worker.id).await?;
  assert!(run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-work")?.is_some());
  assert!(stack.run_records(&worker.id)?.iter().all(|run| run.kind != RunKind::Review));
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  let first =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("first work run is recorded")?;
  let worktree = first.worktree_path.clone().context("paused work retains its worktree")?;
  assert!(Path::new(&worktree).is_dir());

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  let trigger = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "build finished, check the log",
      "system",
      json!({"input_id": "synthetic-fired-work-trigger"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation =
    wait_for_new_run(&stack, &worker.id, &HashSet::from(["run-work".to_string()]), RunKind::Work)
      .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &continuation.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  assert_eq!(continuation.worktree_path.as_deref(), Some(worktree.as_str()));
  assert_eq!(continuation.branch_name, first.branch_name);
  assert_eq!(
    continuation.input_event_ids,
    [trigger["id"].as_str().context("fired trigger has an id")?]
  );
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &continuation.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("build finished, check the log"), "{prompt}");
  assert!(!prompt.contains("add marker"), "{prompt}");
  stack.dispatch.set_executor(None);
  // The continuation commits and publishes its change while it waits at its gate, as its landing push would.
  git(Path::new(&worktree), &["commit", "--allow-empty", "-m", "synthetic continued work"])?;
  repo.publish_worktree(Path::new(&worktree))?;
  write_landed_record(
    &stack,
    &worker.id,
    &repo,
    &git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
  )?;
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Success
  );
  let review_run = wait_for_review(&stack, &worker.id, &continuation.id).await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(Path::new(&worktree)).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn failed_work_with_pending_trigger_still_reports_and_keeps_the_task_open()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 1").await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Failed);
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  let work = stack
    .store()
    .read_run_sync(&worker.id, "run-work")?
    .context("failed work run remains recorded")?;
  assert!(
    Path::new(work.worktree_path.as_deref().context("failed run keeps its worktree")?).exists()
  );
  assert!(stack.completion.pause_reason(&worker.id)?.is_some());
  assert!(stack.run_records(&worker.id)?.iter().all(|run| run.kind != RunKind::Review));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn quick_edit_with_pending_trigger_defers_completion_until_continuation() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack =
    Stack::start(&gate_script_with_native_id(control.path(), "edit done", "edit-native")).await?;
  set_access_key(&stack)?;
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(edit_task("edit the marker", &repo.repo)))
    .await?;
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-edit", "edit the marker").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, "run-edit")?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  let first = stack
    .store()
    .read_run_sync(&worker.id, "run-edit")?
    .context("quick-edit work run is recorded")?;
  let worktree = first.worktree_path.clone().context("quick edit prepares a worktree")?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-edit").await?, RunOutcomeKind::Success);
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(
    stack.run_events(&worker.id)?.iter().all(|event| event["type"] != event_types::TASK_CLOSED),
    "a pending trigger pauses quick-edit completion"
  );
  assert!(Path::new(&worktree).is_dir());

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "quick edit wake",
      "system",
      json!({"input_id": "synthetic-fired-quick-edit-trigger"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation =
    wait_for_new_run(&stack, &worker.id, &HashSet::from(["run-edit".to_string()]), RunKind::Work)
      .await?;
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &continuation.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  assert_eq!(continuation.worktree_path.as_deref(), Some(worktree.as_str()));
  assert_eq!(continuation.backend.as_deref(), Some("fake"));
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &continuation.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("quick edit wake"), "{prompt}");
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Success
  );
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(Path::new(&worktree)).await?;
  assert!(stack.run_records(&worker.id)?.iter().all(|run| run.kind != RunKind::Review));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_and_review_runs_put_the_gh_wrapper_first_on_path() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let temp = tempfile::tempdir()?;
  let worker_path = temp.path().join("worker-path");
  let review_path = temp.path().join("review-path");
  // The record holds the run's PATH on its first line and the ssh that `command -v` resolves on its second.
  let path_script = |record: &Path, summary: &str| {
    format!(
      "printf '%s\\n%s' \"$PATH\" \"$(command -v ssh)\" > '{}'; {}",
      record.display(),
      result_script(summary)
    )
  };
  let stack = Stack::start_with(
    vec![
      script_option("fake", &path_script(&worker_path, "implemented")),
      script_option("fake2", &path_script(&review_path, "review ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?,
    RunOutcomeKind::Success
  );
  let checkout = stack.cfg.charliebot_home.join("checkout");
  let wrapper_dir = checkout.join("rust/crates/runtime/agents/gh_wrapper");
  let guard_dir = checkout.join("rust/crates/runtime/tasks/git_stash_guard");
  let ssh_guard_dir = checkout.join("rust/crates/runtime/agents/ssh_guard");
  let expected_head =
    format!("{}:{}:{}:", wrapper_dir.display(), guard_dir.display(), ssh_guard_dir.display());
  for (label, record) in [("worker", worker_path), ("review", review_path)] {
    let record = fs::read_to_string(record)?;
    let (path_text, resolved_ssh) =
      record.split_once('\n').context("the run records its PATH and its ssh")?;
    assert!(
      path_text.starts_with(&expected_head),
      "{label} PATH {path_text:?} starts with {expected_head:?}"
    );
    assert_eq!(
      resolved_ssh,
      ssh_guard_dir.join("ssh").display().to_string(),
      "{label} ssh resolves to the guard"
    );
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn commit_published_only_on_origin_base_closes_the_reviewed_task() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let branch = "task/review-published";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic reviewed commit"])?;
  repo.publish_worktree(&worktree)?;
  let commit = git(&repo.repo, &["rev-parse", branch])?;
  assert_eq!(git(&repo.repo, &["rev-parse", "origin/main"])?, commit);
  assert_ne!(git(&repo.repo, &["rev-parse", "main"])?, commit);
  write_landed_record(&stack, &worker.id, &repo, &commit)?;
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, &task_spec_markdown("add marker")).await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker.id, "review-run", RunKind::Review)
  };
  stack.register(review).await?;
  stack.record_terminal(&worker.id, "review-run", RunOutcomeKind::Success).await?;

  stack.node_pass(&worker.id).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(&worktree).await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("review delivery closes the task")?;
  assert!(
    close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str() == Some(format!("landed:origin/main@{commit}").as_str()))
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn commit_on_neither_base_ref_reports_blocked_with_the_git_reason() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-unpublished";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic unlanded commit"])?;
  let unlanded_commit = git(&worktree, &["rev-parse", "HEAD"])?;
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, &task_spec_markdown("add marker")).await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker.id, "review-run", RunKind::Review)
  };
  stack.register(review).await?;
  stack.record_terminal(&worker.id, "review-run", RunOutcomeKind::Success).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, verdict) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  assert!(
    head.starts_with("review run review-run ended without landing work run run-work on main: "),
    "{head}"
  );
  assert!(
    head.contains(&unlanded_commit)
      && head.contains("has no ancestor or patch-equivalent commit")
      && head.contains("on origin/main"),
    "{head}"
  );
  // The reviewer's closing words, whole, are the verdict the manager reads.
  assert_eq!(verdict, "review ok");
  assert!(worktree.exists(), "an unproven landing keeps the worktree for recovery");
  Ok(())
}

/// Land the work run that `gate_script` holds: once the run has started, commit and publish its worktree, the change a
/// landing carries, then release the run. The test makes the commit because the agent's own `git` is a guard.
async fn land_gated_work(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  repo: &SyntheticRepo,
  control: &Path,
) -> anyhow::Result<()> {
  wait_for_file(&control.join("started-1"), "the gated work run's start marker").await?;
  let worktree = stack
    .store()
    .read_run_sync(session_id, run_id)?
    .and_then(|run| run.worktree_path)
    .context("work run has a worktree")?;
  git(Path::new(&worktree), &["commit", "--allow-empty", "-m", "synthetic work"])?;
  repo.publish_worktree(Path::new(&worktree))?;
  write_landed_record(
    stack,
    session_id,
    repo,
    &git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
  )?;
  fs::write(control.join("release-1"), "release")?;
  Ok(())
}

/// The environment variable that names the `gh` stand-in directory of a child run; set only in that child.
const GH_STAND_IN_ENV: &str = "CHARLIEBOT_TEST_GH_STAND_IN";
/// The file beside the `gh` stand-in that records each call it answers.
const GH_CALLS_FILE: &str = "gh-calls.txt";

/// Writes a `gh` that records its arguments and answers 200 with no check runs and no workflow runs, which is what
/// GitHub holds for a synthetic commit.
fn write_gh_stand_in(dir: &Path) -> anyhow::Result<()> {
  use std::os::unix::fs::PermissionsExt;
  let script = format!(
    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' \
     '{{\"total_count\":0,\"check_runs\":[],\"workflow_runs\":[]}}'\n",
    dir.join(GH_CALLS_FILE).display()
  );
  let path = dir.join("gh");
  fs::write(&path, script)?;
  fs::set_permissions(&path, Permissions::from_mode(0o755))?;
  Ok(())
}

/// Publishes on main a gated commit that holds the required list, which names the one job of its pull_request workflow.
/// A gated base reads its required list at each commit, so a commit with no list is no commit the gate can judge.
fn publish_required_list(repo: &SyntheticRepo) -> anyhow::Result<()> {
  fs::create_dir_all(repo.repo.join("dev"))?;
  fs::write(repo.repo.join("dev/required-checks.txt"), "rust-test\n")?;
  fs::write(
    repo.repo.join(".github/workflows/ci.yml"),
    "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  rust-test:\n    runs-on: ubuntu-latest\n    steps: []\n",
  )?;
  git(&repo.repo, &["add", "dev/required-checks.txt", ".github/workflows/ci.yml"])?;
  git(&repo.repo, &["commit", "-q", "-m", "synthetic required list"])?;
  git(&repo.repo, &["push", "-q", "origin", "HEAD:main"])?;
  Ok(())
}

/// Publish a workflow with a `pull_request` trigger to the default branch, so the CI gate applies to landings.
fn publish_ci_gate(repo: &SyntheticRepo) -> anyhow::Result<()> {
  fs::create_dir_all(repo.repo.join(".github/workflows"))?;
  fs::write(
    repo.repo.join(".github/workflows/ci.yml"),
    "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs: {}\n",
  )?;
  git(&repo.repo, &["add", ".github/workflows/ci.yml"])?;
  git(&repo.repo, &["commit", "-q", "-m", "synthetic ci gate"])?;
  git(&repo.repo, &["push", "-q", "origin", "HEAD:main"])?;
  Ok(())
}

/// Register the work run on *worktree*'s branch and its review run, both ended with success.
async fn register_work_and_review(
  stack: &Stack,
  worker_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
  worktree: &Path,
) -> anyhow::Result<()> {
  register_work_and_review_pinned(
    stack,
    worker_id,
    repo,
    branch,
    worktree,
    &task_spec_markdown("add marker"),
    None,
  )
  .await
}

/// Register the work run pinned to `work_spec` and its review run, both ended with success. A review pinned to
/// `review_spec` carries that text as its spec, as a review the server spawns does; `None` leaves the review unpinned.
async fn register_work_and_review_pinned(
  stack: &Stack,
  worker_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
  worktree: &Path,
  work_spec: &str,
  review_spec: Option<&str>,
) -> anyhow::Result<()> {
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(worker_id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, work_spec).await?;
  stack.record_terminal(worker_id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(worker_id, "review-run", RunKind::Review)
  };
  if let Some(spec) = review_spec {
    stack.register_with_task_spec(review, spec).await?;
  } else {
    stack.register(review).await?;
  }
  stack.record_terminal(worker_id, "review-run", RunOutcomeKind::Success).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_empty_work_branch_reports_blocked_with_the_no_commit_reason() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  // The worker made no commit: the branch still points at the base it was cut from.
  let branch = "task/review-empty";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, verdict) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  assert!(
    head.starts_with("review run review-run ended without landing work run run-work on main: "),
    "{head}"
  );
  assert!(head.contains("the work run made no commit on task/review-empty"), "{head}");
  assert!(!head.contains("landed"), "{head}");
  assert_eq!(verdict, "review ok");
  Ok(())
}

/// A work branch cut from an older main commit, then reset onto a newer one, made no commit: its tip is a main commit,
/// and the report names that fact and says the work did not land, rather than that it landed on main.
#[tokio::test]
#[ignore = "integration"]
async fn a_work_branch_reset_onto_a_newer_main_commit_reports_no_commit_not_landed()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-reset";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  // Main moves on, and the branch is reset onto the new main commit: the run itself made no commit.
  git(&repo.repo, &["commit", "--allow-empty", "-m", "main moves on"])?;
  git(&repo.repo, &["push", "origin", "HEAD:main"])?;
  git(&worktree, &["reset", "--hard", "origin/main"])?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, _) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  assert!(
    head.starts_with("review run review-run ended without landing work run run-work on main: "),
    "{head}"
  );
  assert!(head.contains("the work run made no commit on task/review-reset"), "{head}");
  assert!(!head.contains("landed on main"), "{head}");
  Ok(())
}

/// A landing put the run's change on main as its own commit and reset the work branch onto it, so the branch tip is a
/// commit the run did not make. The landing record names the commit main holds, and it decides: the report completes.
#[tokio::test]
#[ignore = "integration"]
async fn a_landed_record_completes_a_work_branch_that_a_landing_reset_onto_main()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-landed-reset";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  std::fs::write(worktree.join("marker.txt"), "run\n")?;
  git(&worktree, &["add", "marker.txt"])?;
  git(&worktree, &["commit", "-m", "run commit"])?;
  let run_commit = git(&worktree, &["rev-parse", "HEAD"])?;
  git(&repo.repo, &["cherry-pick", &run_commit])?;
  git(&repo.repo, &["push", "origin", "HEAD:main"])?;
  let landed = git(&repo.repo, &["rev-parse", "HEAD"])?;
  git(&worktree, &["reset", "--hard", &landed])?;
  write_landed_record(&stack, &worker.id, &repo, &landed)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("completion reports to parent")?;
  assert_eq!(report["outcome"], "completed");
  let refs = report["result_refs"].as_array().context("completed report carries result refs")?;
  let landed_ref = format!("landed:origin/main@{landed}");
  assert!(
    refs.iter().any(|value| value.as_str() == Some(landed_ref.as_str())),
    "the report names the landed commit: {refs:?}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_work_commit_on_main_without_a_landing_record_reports_the_missing_gate()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-hand-push";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  // The gate applies to a head that holds the required-checks list, so the work commit holds one.
  fs::create_dir_all(worktree.join("dev"))?;
  fs::write(worktree.join("dev/required-checks.txt"), "rust-test\n")?;
  git(&worktree, &["add", "dev/required-checks.txt"])?;
  git(&worktree, &["commit", "-m", "synthetic work commit"])?;
  let commit = git(&worktree, &["rev-parse", "HEAD"])?;
  // The commit reaches main without a landing record: a hand push that bypasses the gate.
  repo.publish_worktree(&worktree)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, _) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  // Main holds the commit, so the report says it landed; it names the gate that is missing, and never says "not landed".
  assert_eq!(
    head,
    format!(
      "review run review-run ended with work run run-work landed on main at {}, and it is not delivered: landed \
       without the CI gate: the task holds no landing record",
      &commit[..12]
    )
  );
  Ok(())
}

/// A commit that reached main under a landing record whose CI observation timed out — a record an older landing
/// wrote — is reported as landed on main: main holds the commit, so the work is a landing, but the record does not
/// read `landed`, so the work is not delivered. No check run is read: the delivery gate reads the record alone.
///
/// The body runs in a child whose PATH starts with a `gh` stand-in, so a check-run read would be recorded and fail
/// the parent.
#[tokio::test]
#[ignore = "integration"]
async fn a_work_commit_on_main_whose_observation_timed_out_is_reported_as_landed()
-> anyhow::Result<()> {
  let root = tempfile::tempdir()?;
  let stand_in = root.path().join("gh-stand-in");
  fs::create_dir(&stand_in)?;
  write_gh_stand_in(&stand_in)?;
  let output = Command::new(std::env::current_exe()?)
    .args([
      "--exact",
      "a_work_commit_on_main_whose_observation_timed_out_is_reported_as_landed_child",
    ])
    .env(GH_STAND_IN_ENV, &stand_in)
    .env("PATH", format!("{}:{}", stand_in.display(), std::env::var("PATH")?))
    .output()?;
  assert!(
    output.status.success(),
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  // The delivery reads the landing record alone: no `gh` call for the commit's check runs reaches the stand-in.
  let calls = fs::read_to_string(stand_in.join(GH_CALLS_FILE)).unwrap_or_default();
  assert!(!calls.contains("check-runs"), "the delivery read a check run: {calls}");
  Ok(())
}

/// The body of `a_work_commit_on_main_whose_observation_timed_out_is_reported_as_landed`. It runs only in that test's
/// child, under its stand-in, and passes as a plain test otherwise.
#[tokio::test]
async fn a_work_commit_on_main_whose_observation_timed_out_is_reported_as_landed_child()
-> anyhow::Result<()> {
  if std::env::var_os(GH_STAND_IN_ENV).is_none() {
    return Ok(());
  };
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  publish_required_list(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let branch = "task/review-timed-out";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic timed-out commit"])?;
  repo.publish_worktree(&worktree)?;
  let commit = git(&repo.repo, &["rev-parse", branch])?;
  // The write reached main, and the record an older landing wrote for it timed out before its CI verdict.
  let record = LandingRecord {
    approved_sha: None,
    state: STATE_CI_TIMEOUT.to_string(),
    repo: repo.repo.to_string_lossy().into_owned(),
    base: "main".to_string(),
    sha: commit.clone(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: Some(UtcDateTime::now().to_str()),
    rebase_retries: 0,
    queue_ref: None,
    base_before: Some(git(&repo.repo, &["rev-parse", "main^"])?),
    fix_rounds: 0,
    conflict_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: Some("the CI of the commit is still running".to_string()),
  };
  fs::write(
    stack.store().session_dir(&worker.id).join(LANDING_FILE_NAME),
    serde_json::to_string(&record)?,
  )?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, _) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  assert!(
    head.starts_with(&format!(
      "review run review-run ended with work run run-work landed on main at {}, and it is not delivered: ",
      &commit[..12]
    )),
    "{head}"
  );
  // The record is not `landed`, so the delivery refuses the landing with the state the record holds.
  assert!(
    head
      .contains("the landing record holds state ci-timeout: the CI of the commit is still running"),
    "{head}"
  );
  assert!(!head.contains("ended without landing"), "{head}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_work_commit_on_main_with_a_landed_record_closes_the_reviewed_task() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let branch = "task/review-gated";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic gated commit"])?;
  repo.publish_worktree(&worktree)?;
  let commit = git(&repo.repo, &["rev-parse", branch])?;
  // The landing record of a commit that reached main through the gate.
  let record = LandingRecord {
    approved_sha: None,
    state: STATE_LANDED.to_string(),
    repo: repo.repo.to_string_lossy().into_owned(),
    base: "main".to_string(),
    sha: commit.clone(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    conflict_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  };
  fs::write(
    stack.store().session_dir(&worker.id).join(LANDING_FILE_NAME),
    serde_json::to_string(&record)?,
  )?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;

  stack.node_pass(&worker.id).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(&worktree).await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("review delivery closes the task")?;
  assert!(
    close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str() == Some(format!("landed:origin/main@{commit}").as_str()))
  );
  Ok(())
}

/// Names the synthetic origin by a file URL, as a repository's origin is named in production: the landing check reads the
/// owner and repository path from origin's URL, and a bare path has none.
fn name_origin_as_url(repo: &SyntheticRepo) -> anyhow::Result<()> {
  git(&repo.repo, &["remote", "set-url", "origin", &format!("file://{}", repo.origin.display())])?;
  Ok(())
}

/// Writes the task's landing record in state `review-needed` on head `sha`: the record of a review whose head moved.
fn write_review_needed_record(stack: &Stack, session_id: &str, sha: &str) -> anyhow::Result<()> {
  let record = LandingRecord {
    approved_sha: None,
    state: STATE_REVIEW_NEEDED.to_string(),
    repo: "synthetic/synthetic".to_string(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    conflict_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: Some("the head moved to a change that its review did not read".to_string()),
  };
  fs::write(
    stack.store().session_dir(session_id).join(LANDING_FILE_NAME),
    serde_json::to_string(&record)?,
  )?;
  Ok(())
}

/// Write the session's landing record for *sha* as landed on the repository's base, as `charliebot land` writes it.
fn write_landed_record(
  stack: &Stack,
  session_id: &str,
  repo: &SyntheticRepo,
  sha: &str,
) -> anyhow::Result<()> {
  repo.name_origin_as_github()?;
  let record = LandingRecord {
    approved_sha: None,
    state: STATE_LANDED.to_string(),
    repo: repo.repo.to_string_lossy().into_owned(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    conflict_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  };
  fs::write(
    stack.store().session_dir(session_id).join(LANDING_FILE_NAME),
    serde_json::to_string(&record)?,
  )?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_rebased_landing_delivers_the_landed_commit_not_the_reviewed_head() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let branch = "task/review-rebased";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  fs::write(worktree.join("work.txt"), "work\n")?;
  git(&worktree, &["add", "work.txt"])?;
  git(&worktree, &["commit", "-q", "-m", "synthetic reviewed work"])?;
  let reviewed = git(&worktree, &["rev-parse", "HEAD"])?;
  // Main moves on, and the work lands on it as a rebased commit: the reviewed head never reaches main.
  git(&repo.repo, &["commit", "-q", "--allow-empty", "-m", "synthetic main advances"])?;
  git(&repo.repo, &["cherry-pick", &reviewed])?;
  git(&repo.repo, &["push", "-q", "origin", "HEAD:main"])?;
  let commit = git(&repo.repo, &["rev-parse", "HEAD"])?;
  assert_ne!(commit, reviewed);
  write_landed_record(&stack, &worker.id, &repo, &commit)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;

  stack.node_pass(&worker.id).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(&worktree).await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("review delivery closes the task")?;
  assert!(
    close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str() == Some(format!("landed:origin/main@{commit}").as_str()))
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_squashed_landing_delivers_the_squash_commit() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let branch = "task/review-squashed";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  for file in ["first.txt", "second.txt"] {
    fs::write(worktree.join(file), "work\n")?;
    git(&worktree, &["add", file])?;
    git(&worktree, &["commit", "-q", "-m", &format!("synthetic {file}")])?;
  }
  // The base squashes the branch's two commits into one commit of its own: the branch tip never reaches main.
  git(&repo.repo, &["merge", "-q", "--squash", branch])?;
  git(&repo.repo, &["commit", "-q", "-m", "synthetic squashed work"])?;
  git(&repo.repo, &["push", "-q", "origin", "HEAD:main"])?;
  let commit = git(&repo.repo, &["rev-parse", "HEAD"])?;
  assert_ne!(commit, git(&worktree, &["rev-parse", "HEAD"])?);
  write_landed_record(&stack, &worker.id, &repo, &commit)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;

  stack.node_pass(&worker.id).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  wait_for_worktree_removed(&worktree).await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("review delivery closes the task")?;
  assert!(
    close["result_refs"]
      .as_array()
      .unwrap()
      .iter()
      .any(|value| value.as_str() == Some(format!("landed:origin/main@{commit}").as_str()))
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_landing_review_after_a_blocked_work_run_is_the_run_the_close_cites() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", Some(&repo.repo))))
    .await?;
  let branch = "task/review-after-blocked";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic gated commit"])?;
  repo.publish_worktree(&worktree)?;
  let commit = git(&repo.repo, &["rev-parse", branch])?;
  write_landed_record(&stack, &worker.id, &repo, &commit)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  // The work run ended BLOCKED; the review run after it landed the work and says so in its closing words.
  write_events(
    &events_file(&stack, &worker.id, "run-work"),
    &[json!({"type":"result","result":"BLOCKED: the marker is not on main yet."})],
  )?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"W is landed on main."})],
  )?;

  stack.node_pass(&worker.id).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  let close = stack
    .run_events(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("review delivery closes the task")?;
  assert_eq!(
    close["summary"].as_str(),
    Some(
      format!(
        "W is landed on main.\n\ncharliebot session conclusion --session {} --run review-run",
        worker.id
      )
      .as_str()
    )
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_landing_review_checks_the_outputs_its_work_run_declares() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let branch = "task/review-missing-output";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic gated commit"])?;
  repo.publish_worktree(&worktree)?;
  let commit = git(&repo.repo, &["rev-parse", branch])?;
  write_landed_record(&stack, &worker.id, &repo, &commit)?;
  // The work run declares an output that no run writes. The review run pins its own review text, as the server's
  // review spawn does, so the declaration reaches the close only through the work run it reviews.
  let missing = repo.repo.join("artifacts/never-written.txt");
  let work_spec = format!("add marker\n\n## Expected Outputs\n- {}\n", missing.display());
  register_work_and_review_pinned(
    &stack,
    &worker.id,
    &repo,
    branch,
    &worktree,
    &work_spec,
    Some("review of work run run-work"),
  )
  .await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"W is landed on main."})],
  )?;

  stack.node_pass(&worker.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert!(
    summary.contains(&format!("missing expected output: {}", missing.display())),
    "{summary}"
  );
  assert_eq!(summary.matches("missing expected output:").count(), 1, "{summary}");
  assert_eq!(stack.store().task_state(&worker.id)?, "cancelled");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_landing_record_naming_a_commit_missing_from_main_still_refuses() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  publish_ci_gate(&repo)?;
  name_origin_as_url(&repo)?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let branch = "task/review-record-missing";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&worker.id);
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic unpublished commit"])?;
  let unpublished = git(&worktree, &["rev-parse", "HEAD"])?;
  // The record says the commit reached main, but main never received it.
  write_landed_record(&stack, &worker.id, &repo, &unpublished)?;
  register_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  write_events(
    &events_file(&stack, &worker.id, "review-run"),
    &[json!({"type":"result","result":"review ok"})],
  )?;

  stack.node_pass(&worker.id).await?;
  let report = child_reports(&stack, &manager.id)?
    .into_iter()
    .next()
    .context("landing failure reports to parent")?;
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("blocked report has a summary")?;
  let (head, _) =
    summary.split_once("\n\nReview verdict:\n").context("blocked report quotes the verdict")?;
  // Main does not hold the commit, so the record is settled as a landing error that says so, and the report says not landed.
  assert!(
    head.starts_with(&format!(
      "review run review-run ended without landing work run run-work on main: the landing record holds state \
       landing-error: the record names {unpublished} as landed, but origin/main does not hold it: "
    )),
    "{head}"
  );
  assert!(head.contains("is not an ancestor of origin/main"), "{head}");
  assert!(worktree.exists(), "an unproven landing keeps the worktree for recovery");
  Ok(())
}

/// Registers an unlanded work run of `worker_id` and its first review, a synthetic run that ends
/// Success with `events` as its output. Returns the first review's id.
async fn register_unlanded_work_and_first_review(
  stack: &Stack,
  repo: &SyntheticRepo,
  worker_id: &str,
  events: &[Value],
) -> anyhow::Result<String> {
  let branch = "task/review-unpublished";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(worker_id);
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic unlanded commit"])?;
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(worker_id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, &task_spec_markdown("add marker")).await?;
  stack.record_terminal(worker_id, "run-work", RunOutcomeKind::Success).await?;
  let first_id = control_events::stable_run_id(worker_id, "review:run-work:1");
  // The count is not the branch's own (one commit): a retry that reuses the first review's count
  // shows it. A launched run records its start, which orders the retry after it.
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    work_commits: Some(2),
    started_at: Some(UtcDateTime::now()),
    ..synthetic_run(worker_id, &first_id, RunKind::Review)
  };
  stack.register(review).await?;
  write_events(&events_file(stack, worker_id, &first_id), events)?;
  stack.record_terminal(worker_id, &first_id, RunOutcomeKind::Success).await?;
  Ok(first_id)
}

#[tokio::test]
#[ignore = "integration"]
async fn empty_review_starts_one_retry_that_is_judged_on_its_own() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &result_script("")),
      script_option("fake3", &shared_gate_script(control.path(), "review retry ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  let first = register_unlanded_work_and_first_review(
    &stack,
    &repo,
    &worker.id,
    &[json!({"type":"result","result":""})],
  )
  .await?;

  stack.node_pass(&worker.id).await?;
  let retry =
    wait_for_new_run(&stack, &worker.id, &HashSet::from([first.clone()]), RunKind::Review).await?;
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  assert_eq!(retry.work_commits, Some(2));
  wait_for_file(&control.path().join("started"), "the retry review's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  // A replay of the empty review, and a later pass, start no second retry while the retry runs.
  stack.node_pass(&worker.id).await?;
  let reviews =
    stack.run_records(&worker.id)?.into_iter().filter(|run| run.kind == RunKind::Review).count();
  assert_eq!(reviews, 2);
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  fs::write(control.path().join("release"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert_eq!(summary.lines().last(), Some("review retry ok"), "{summary}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn empty_retry_reports_blocked_naming_both_review_runs() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &result_script("")),
      script_option("fake3", &result_script("")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  let first = register_unlanded_work_and_first_review(
    &stack,
    &repo,
    &worker.id,
    &[json!({"type":"result","result":""})],
  )
  .await?;

  stack.node_pass(&worker.id).await?;
  let retry =
    wait_for_new_run(&stack, &worker.id, &HashSet::from([first.clone()]), RunKind::Review).await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert!(summary.contains("retried once"), "{summary}");
  assert!(summary.contains(&first) && summary.contains(&retry.id), "{summary}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_with_closing_words_that_did_not_land_reports_blocked_without_a_retry()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  stack.dispatch.set_executor(None);
  register_unlanded_work_and_first_review(
    &stack,
    &repo,
    &worker.id,
    &[json!({"type":"result","result":"review ok"})],
  )
  .await?;

  stack.node_pass(&worker.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert_eq!(summary.lines().last(), Some("review ok"), "{summary}");
  let reviews =
    stack.run_records(&worker.id)?.into_iter().filter(|run| run.kind == RunKind::Review).count();
  assert_eq!(reviews, 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn blocked_child_report_carries_landing_summary_to_parent_history() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![script_option("fake", &result_script("parent received the report"))],
    vec!["fake".to_string()],
  )
  .await?;
  let parent = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let child = stack
    .node(
      "worker",
      Some(&parent.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let branch = "task/review-report";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(&child.id);
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic unlanded commit"])?;
  let unlanded_commit = git(&worktree, &["rev-parse", "HEAD"])?;
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(&child.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, &task_spec_markdown("add marker")).await?;
  stack.record_terminal(&child.id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&child.id, "review-run", RunKind::Review)
  };
  stack.register(review).await?;
  stack.record_terminal(&child.id, "review-run", RunOutcomeKind::Success).await?;
  stack.node_pass(&child.id).await?;
  let guard = ProcessGroupGuard::new();
  let manager_run = wait_for_run_kind(&stack, &guard, &parent.id, RunKind::ManagerTurn).await?;
  let prompt = fs::read_to_string(
    stack.store().run_dir(&parent.id, &manager_run.id).join("launch_prompt.md"),
  )?;
  let reports = child_reports(&stack, &parent.id)?;
  assert_eq!(reports.len(), 1);
  let summary = reports[0]["summary"].as_str().context("blocked report has a summary")?;
  assert!(
    summary.contains(&unlanded_commit)
      && summary.contains("has no ancestor or patch-equivalent commit")
      && summary.contains("on origin/main"),
    "{summary}"
  );
  assert!(
    prompt.contains(&format!("[Report from task {} | outcome blocked] {summary}", child.id)),
    "{prompt}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_with_pending_trigger_pauses_merge_and_continues_the_review() -> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gate_script_with_native_id(control.path(), "review approved", "review-native"),
      ),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let worker = stack
    .node("worker", None, TaskProfile::Worker, Some(implement_task("add marker", None)))
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  assert!(stack.completion.pause_reason(&worker.id)?.is_some());
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert_eq!(
    stack.run_records(&worker.id)?.iter().filter(|run| run.kind == RunKind::Review).count(),
    1,
    "the pending trigger pauses the successful review before landing"
  );

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  let trigger = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-fired-review-trigger"}),
    )
    .await?;
  let dispatch = stack.dispatch.dispatch_pending(&worker.id).await?;
  assert_eq!(dispatch["launch"], true);
  let second_review = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(second_review.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(second_review.backend.as_deref(), Some("fake2"));
  assert_eq!(second_review.model.as_deref(), Some("fake2-model"));
  assert_eq!(
    second_review.input_event_ids,
    [trigger["id"].as_str().context("fired trigger has an id")?]
  );
  wait_for_file(&control.path().join("started-2"), "the gated continuation run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &second_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::write(control.path().join("release-2"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &second_review.id).await?,
    RunOutcomeKind::Success
  );
  let prompt = fs::read_to_string(
    stack.store().run_dir(&worker.id, &second_review.id).join("launch_prompt.md"),
  )?;
  assert!(prompt.contains("[Scheduled trigger] CI passed"), "{prompt}");
  assert!(!prompt.contains("add marker"), "{prompt}");
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn failed_review_continuation_reports_failure_to_parent() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &gated_review_then_failure_script(control.path())),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("add marker", Some(&repo.repo))),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "add marker").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let work =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("work run is recorded")?;
  let worktree = PathBuf::from(work.worktree_path.context("work run has a worktree")?);
  fs::write(worktree.join("marker.txt"), "marked\n")?;
  git(&worktree, &["add", "-A"])?;
  git(&worktree, &["commit", "-m", "the work"])?;
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-review-continuation-wake"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(continuation.review_of_run_id.as_deref(), Some("run-work"));
  stack.dispatch.set_executor(None);
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports[0]["outcome"], "failed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn review_continuation_fails_when_its_backend_is_removed() -> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gate_script_with_native_id(control.path(), "review approved", "review-native"),
      ),
    ],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);
  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  wait_for_file(&control.path().join("started-1"), "the first gated run's start marker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;

  let mut config: CharlieBotConfig = (*stack.cfg).clone();
  config.backends.options.retain(|option| option.id != "fake2");
  stack.replace_config(config)?;
  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-review-backend-removed-wake"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(continuation.backend.as_deref(), Some("fake2"));
  stack.dispatch.set_executor(None);
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );
  assert_eq!(fs::read_to_string(control.path().join("count"))?, "1");
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports[0]["outcome"], "failed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn continued_review_quota_failure_fails_over_to_next_pool_member() -> anyhow::Result<()> {
  let review_control = tempfile::tempdir()?;
  let retry_control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gated_review_then_script(review_control.path(), &spent_quota_script()),
      ),
      script_option("fake3", &shared_gate_script(retry_control.path(), "review failover ok")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.pools.extend([
    PoolConfig {
      id: "writerpool".to_string(),
      label: "Writer".to_string(),
      members: vec![PoolMember { backend: "fake".to_string() }],
      visible: true,
    },
    PoolConfig {
      id: "reviewpool".to_string(),
      label: "Review".to_string(),
      members: vec![
        PoolMember { backend: "fake2".to_string() },
        PoolMember { backend: "fake3".to_string() },
      ],
      visible: true,
    },
  ]);
  cfg.backends.calls = [(CallClass::Review, CallTarget::Session)].into_iter().collect();
  stack.replace_config(cfg)?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &worker.id,
      charliebot_agents::backend_pool::METADATA_OWNER,
      Map::from_iter([(
        "route".to_string(),
        serde_json::to_value(BackendRoute {
          backends: vec!["writerpool".to_string(), "reviewpool".to_string()],
          reason: "continued review route".to_string(),
        })?,
      )]),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);

  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(first_review.backend.as_deref(), Some("fake2"));
  wait_for_file(&review_control.path().join("started-1"), "the first review run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(review_control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  let trigger = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-continued-review-402"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(continuation.backend.as_deref(), Some("fake2"));
  assert_eq!(continuation.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );

  let pool = Arc::clone(&stack.pool);
  assert!(cooled_until(&pool, "fake2").is_some(), "the spent reviewer cools");
  let retry = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone(), continuation.id.clone()]),
    RunKind::Review,
  )
  .await?;
  wait_for_file(&retry_control.path().join("started"), "the failover review retry's start marker")
    .await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  assert_eq!(retry.retry_of_run_id.as_deref(), Some(continuation.id.as_str()));
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(retry.input_event_ids, [trigger["id"].as_str().context("fired trigger has an id")?]);
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  let switches: Vec<Value> = stack
    .run_events(&worker.id)?
    .into_iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
    .collect();
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"], "fake2");
  assert_eq!(switches[0]["to"], "fake3");
  assert_eq!(switches[0]["set"], "reviewpool");

  stack.dispatch.set_executor(None);
  fs::write(retry_control.path().join("release"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn continued_review_quota_failure_uses_calls_review_pool_when_worker_uses_another_pool()
-> anyhow::Result<()> {
  let review_control = tempfile::tempdir()?;
  let retry_control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gated_review_then_script(review_control.path(), &spent_quota_script()),
      ),
      script_option("fake3", &shared_gate_script(retry_control.path(), "review failover ok")),
    ],
    Vec::new(),
  )
  .await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.pools = vec![
    PoolConfig {
      id: "workpool".to_string(),
      label: "Work".to_string(),
      members: vec![PoolMember { backend: "fake".to_string() }],
      visible: true,
    },
    PoolConfig {
      id: "reviewpool".to_string(),
      label: "Review".to_string(),
      members: vec![
        PoolMember { backend: "fake2".to_string() },
        PoolMember { backend: "fake3".to_string() },
      ],
      visible: true,
    },
  ];
  cfg.backends.calls = [
    (CallClass::Worker, CallTarget::Backend("workpool".to_string())),
    (CallClass::Review, CallTarget::Backend("reviewpool".to_string())),
  ]
  .into_iter()
  .collect();
  stack.replace_config(cfg)?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node_on(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
      "workpool",
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &worker.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(POOL_MEMBER_FIELD.to_string(), json!("fake"))]),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);

  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(first_review.backend.as_deref(), Some("fake2"));
  wait_for_file(&review_control.path().join("started-1"), "the first review run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(review_control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-split-pool-review-402"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );

  let retry = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone(), continuation.id.clone()]),
    RunKind::Review,
  )
  .await?;
  wait_for_file(
    &retry_control.path().join("started"),
    "the split-pool review retry's start marker",
  )
  .await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  let worker_meta = stack.store().load_task_meta(&worker.id).await?;
  assert_eq!(worker_meta.backend, "workpool", "review failover keeps the worker's own pool");
  assert_eq!(
    worker_meta.extra(POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "review failover keeps the worker's member"
  );

  let switches: Vec<Value> = stack
    .run_events(&worker.id)?
    .into_iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
    .collect();
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["set"], "reviewpool");

  stack.dispatch.set_executor(None);
  fs::write(retry_control.path().join("release"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn continued_review_non_quota_failure_reports_failure_to_parent() -> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let non_quota = format!(
    "printf '%s\\n' '{}'; exit 1",
    serde_json::to_string(&json!({
      "type": "result",
      "subtype": "error",
      "is_error": true,
      "result": "API Error: 400 Bad Request",
    }))
    .expect("JSON event serializes")
  );
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option("fake2", &gated_review_then_script(control.path(), &non_quota)),
      script_option("fake3", &result_script("unused")),
    ],
    vec!["fake".to_string(), "fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);

  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  wait_for_file(&control.path().join("started-1"), "the first review run's start marker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-continued-review-500"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(continuation.review_of_run_id.as_deref(), Some("run-work"));
  stack.dispatch.set_executor(None);
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );

  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  assert_eq!(reports[0]["outcome"], "failed");
  wait_for_task_state(&stack, &worker.id, "archived").await?;
  assert!(stack.run_records(&worker.id)?.iter().all(|run| run.retry_of_run_id.is_none()));
  assert!(
    stack
      .run_events(&worker.id)?
      .into_iter()
      .all(|event| event["type"] != event_types::QUOTA_FAILOVER),
    "a non-quota failure writes no failover event"
  );
  Ok(())
}

/// The reviewer selection of `worker` with no tried or used backend, for the stack's target pool.
fn select_review(
  stack: &Stack,
  pool: &BackendPool,
  worker: &str,
  tried: &[String],
) -> anyhow::Result<ReviewerBackendDecision> {
  review::select_reviewer_backend(
    &stack.cfg,
    &pool.selector(&stack.cfg),
    ReviewScope {
      route: None,
      worker_backend: worker,
      worker_model: Some("worker-model"),
      tried_backends: tried,
      used_backends: &HashSet::new(),
      earlier_review_models: &[],
    },
  )
}

#[tokio::test]
#[ignore = "integration"]
async fn reviewer_takes_an_image_reader_from_the_target_pool_over_a_member_that_cannot_read()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("reader", "exit 0"),
      script_option_without_image_reads("blind", "exit 0"),
      script_option("worker", "exit 0"),
    ],
    vec!["blind".to_string(), "reader".to_string()],
  )
  .await?;
  let selection = select_review(&stack, &test_pool(), "worker", &[])?;
  assert!(matches!(
    selection,
    ReviewerBackendDecision::Selected((backend, _, _)) if backend == "reader"
  ));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn reviewer_falls_back_to_a_worker_that_can_read_when_the_target_has_no_image_reader()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option("worker", "exit 0"), script_option_without_image_reads("blind", "exit 0")],
    vec!["blind".to_string()],
  )
  .await?;
  let selection = select_review(&stack, &test_pool(), "worker", &[])?;
  assert!(matches!(
    selection,
    ReviewerBackendDecision::Selected((backend, _, _)) if backend == "worker"
  ));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_retry_takes_only_an_image_reader_and_names_the_skipped_members_when_none_is_left()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("reader", "exit 0"),
      script_option_without_image_reads("blind", "exit 0"),
      script_option("worker", "exit 0"),
    ],
    vec!["blind".to_string(), "reader".to_string()],
  )
  .await?;
  let pool = test_pool();
  // The reader failed the review, so the retry falls through to the worker's backend, which can read.
  let retry = select_review(&stack, &pool, "worker", &["reader".to_string()])?;
  assert!(matches!(
    retry,
    ReviewerBackendDecision::Selected((backend, _, _)) if backend == "worker"
  ));

  let stack = Stack::start_with(
    vec![
      script_option("reader", "exit 0"),
      script_option_without_image_reads("blind", "exit 0"),
      script_option_without_image_reads("blind_worker", "exit 0"),
    ],
    vec!["blind".to_string(), "reader".to_string()],
  )
  .await?;
  let ReviewerBackendDecision::Unavailable { reason } =
    select_review(&stack, &test_pool(), "blind_worker", &["reader".to_string()])?
  else {
    anyhow::bail!("a retry with no image reader left selected a backend");
  };
  assert!(reason.contains("- blind: run requires image reads"), "{reason}");
  assert!(reason.contains("- blind_worker: writer backend; run requires image reads"), "{reason}");
  assert!(reason.contains("- reader: failed reviewer"), "{reason}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_with_no_image_reader_is_blocked_and_names_each_skipped_member()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option_without_image_reads("blind", "exit 0"),
      script_option_without_image_reads("worker", "exit 0"),
    ],
    vec!["blind".to_string()],
  )
  .await?;
  let ReviewerBackendDecision::Unavailable { reason } =
    select_review(&stack, &test_pool(), "worker", &[])?
  else {
    anyhow::bail!("a review with no image reader selected a backend");
  };
  assert!(reason.contains("- blind: run requires image reads"), "{reason}");
  assert!(reason.contains("- worker: writer backend; run requires image reads"), "{reason}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_continued_review_quota_failure_skips_a_member_that_cannot_read_images()
-> anyhow::Result<()> {
  let review_control = tempfile::tempdir()?;
  let retry_control = tempfile::tempdir()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("implemented")),
      script_option(
        "fake2",
        &gated_review_then_script(review_control.path(), &spent_quota_script()),
      ),
      script_option_without_image_reads("blind", &result_script("unused")),
      script_option("fake3", &shared_gate_script(retry_control.path(), "review passed")),
    ],
    Vec::new(),
  )
  .await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.pools = vec![
    PoolConfig {
      id: "workpool".to_string(),
      label: "Work".to_string(),
      members: vec![PoolMember { backend: "fake".to_string() }],
      visible: true,
    },
    PoolConfig {
      id: "reviewpool".to_string(),
      label: "Review".to_string(),
      members: vec![
        PoolMember { backend: "fake2".to_string() },
        PoolMember { backend: "blind".to_string() },
        PoolMember { backend: "fake3".to_string() },
      ],
      visible: true,
    },
  ];
  cfg.backends.calls = [
    (CallClass::Worker, CallTarget::Backend("workpool".to_string())),
    (CallClass::Review, CallTarget::Backend("reviewpool".to_string())),
  ]
  .into_iter()
  .collect();
  stack.replace_config(cfg)?;
  set_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node_on(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
      "workpool",
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &worker.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(POOL_MEMBER_FIELD.to_string(), json!("fake"))]),
    )
    .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, "run-work").await?, RunOutcomeKind::Success);

  let first_review = wait_for_review(&stack, &worker.id, "run-work").await?;
  assert_eq!(first_review.backend.as_deref(), Some("fake2"));
  wait_for_file(&review_control.path().join("started-1"), "the first review run's start marker")
    .await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, &first_review.id)?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }
  fs::create_dir_all(
    pending_trigger_path(&stack, &worker.id).parent().context("trigger directory exists")?,
  )?;
  fs::write(pending_trigger_path(&stack, &worker.id), pending_trigger_record(&worker.id))?;
  fs::write(review_control.path().join("release-1"), "release")?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &first_review.id).await?,
    RunOutcomeKind::Success
  );
  stack.node_pass(&worker.id).await?;

  fs::remove_file(pending_trigger_path(&stack, &worker.id))?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "CI passed",
      "system",
      json!({"input_id": "synthetic-continued-review-image-failover"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let continuation = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone()]),
    RunKind::Review,
  )
  .await?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, &continuation.id).await?,
    RunOutcomeKind::Failed
  );

  let retry = wait_for_new_run(
    &stack,
    &worker.id,
    &HashSet::from(["run-work".to_string(), first_review.id.clone(), continuation.id.clone()]),
    RunKind::Review,
  )
  .await?;
  wait_for_file(&retry_control.path().join("started"), "the review retry's start marker").await?;
  if let Some(pid) = stack.store().read_run_sync(&worker.id, &retry.id)?.and_then(|run| run.pid) {
    guard.track(pid);
  }
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  stack.dispatch.set_executor(None);
  fs::write(retry_control.path().join("release"), "release")?;
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok(())
}

/// A script-run spec that lists one test condition.
const LISTED_SPEC: &str =
  "## Goal\n\nRun the synthetic scripts.\n\n## Test Conditions\n\n- timeout of 30 seconds | own\n";

/// The work run of a script-run task whose spec is `spec`, and the conditions check that follows on `check_backend`.
/// Returns the parent's child reports and the check run's id. The spec comes after the stack, so a test can write paths
/// under the stack's home into it.
async fn script_run_checked_on(
  stack: &Stack,
  spec: &str,
  check_backend: &str,
) -> anyhow::Result<(Vec<Value>, String)> {
  let (manager, worker) = script_run_nodes(stack, spec).await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(stack, &worker, "run-work", spec).await?;
  assert_eq!(wait_for_run(stack, &guard, &worker, "run-work").await?, RunOutcomeKind::Success);
  let check = wait_for_conditions_check(stack, &guard, &worker, "run-work").await?;
  assert_eq!(check.backend.as_deref(), Some(check_backend));
  let reports = wait_for_child_reports(stack, &manager, 1).await?;
  let kinds: Vec<RunKind> = stack.run_records(&worker)?.iter().map(|run| run.kind).collect();
  assert_eq!(kinds.len(), 2, "the task holds exactly its work run and conditions check: {kinds:?}");
  assert!(kinds.contains(&RunKind::Work) && kinds.contains(&RunKind::ConditionsCheck), "{kinds:?}");
  let landing = read_landing_record(&stack.store().session_dir(&worker))?;
  assert!(landing.is_none(), "the task holds no landing record: {landing:?}");
  Ok((reports, check.id))
}

/// A manager and its script-run worker whose spec is `spec`.
async fn script_run_nodes(stack: &Stack, spec: &str) -> anyhow::Result<(String, String)> {
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let task = TaskSpec { task_type: Some(TaskType::ScriptRun), ..implement_task(spec, None) };
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;
  Ok((manager.id, worker.id))
}

/// The conditions check of the work run `work_run_id`, once it has ended successfully.
async fn wait_for_conditions_check(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  session_id: &str,
  work_run_id: &str,
) -> anyhow::Result<RunRecord> {
  let check_id =
    control_events::stable_run_id(session_id, &format!("conditions_check:{work_run_id}"));
  let deadline = Instant::now() + TEST_DEADLINE;
  while stack.store().read_run_sync(session_id, &check_id)?.is_none() {
    anyhow::ensure!(
      Instant::now() < deadline,
      "the work run did not register its conditions check"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  assert_eq!(wait_for_run(stack, guard, session_id, &check_id).await?, RunOutcomeKind::Success);
  stack.store().read_run_sync(session_id, &check_id)?.context("the check run record exists")
}

#[tokio::test]
#[ignore = "integration"]
async fn a_listed_condition_that_mismatches_completes_the_script_run_with_the_check_ref()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &substituted_script("fake-model", "scripts ran")),
      script_option(
        "fake2",
        &result_script(
          "CONDITIONS: mismatch\n| timeout | own | page timeout is 60 seconds (page_load.py:12) | no |",
        ),
      ),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  let (reports, check_id) = script_run_checked_on(&stack, LISTED_SPEC, "fake2").await?;
  let worker_id = reports[0]["child_session_id"].as_str().context("the report names its child")?;
  wait_for_task_state(&stack, worker_id, "completed").await?;
  let closes = stack
    .run_events(worker_id)?
    .into_iter()
    .filter(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .count();
  assert_eq!(closes, 1);
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "completed");
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  let lead = format!("CONDITIONS: mismatch\n{}\n", substituted_line("fake-model"));
  assert!(summary.starts_with(&lead), "{summary}");
  assert!(summary.contains("scripts ran"), "the work run's report stays in the summary: {summary}");
  let refs = reports[0]["result_refs"].as_array().context("the report has refs")?;
  assert!(refs.contains(&json!("run:run-work")), "{refs:?}");
  assert!(refs.contains(&json!(format!("review:{check_id}"))), "{refs:?}");
  Ok(())
}

/// A mismatch still reports blocked when the completion's own gate finds a missing expected output: the report
/// leads with the check's verdict and names the output the run did not write.
#[tokio::test]
#[ignore = "integration"]
async fn a_mismatch_with_a_missing_expected_output_reports_blocked() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("scripts ran")),
      script_option(
        "fake2",
        &result_script(
          "CONDITIONS: mismatch\n| timeout | own | page timeout is 60 seconds (page_load.py:12) | no |",
        ),
      ),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  let missing = stack.cfg.charliebot_home.join("expected-output-never-written.txt");
  let spec = format!("{LISTED_SPEC}\n## Expected Outputs\n- {}\n", missing.display());
  let (reports, _check_id) = script_run_checked_on(&stack, &spec, "fake2").await?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("the blocked report has a summary")?;
  assert!(summary.starts_with("CONDITIONS: mismatch"), "{summary}");
  assert!(
    summary.contains(&format!("missing expected output: {}", missing.display())),
    "{summary}"
  );
  let worker_id = reports[0]["child_session_id"].as_str().context("the report names its child")?;
  wait_for_task_state(&stack, worker_id, "cancelled").await?;
  Ok(())
}

/// A task that a server left open after its mismatch report closes at the next start, and the parent hears nothing new.
#[tokio::test]
#[ignore = "integration"]
async fn startup_recovery_closes_a_reported_mismatch_without_a_second_report() -> anyhow::Result<()>
{
  let (stack, manager, worker) =
    listed_script_run(&result_script("unused"), &result_script("unused")).await?;
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  let check = RunRecord {
    backend: Some("fake2".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker, "run-check", RunKind::ConditionsCheck)
  };
  stack.register(check).await?;
  let path = events_file(&stack, &worker, "run-check");
  fs::create_dir_all(path.parent().context("run directory exists")?)?;
  write_events(&path, &[json!({"type":"result","result":"CONDITIONS: mismatch"})])?;
  for run_id in ["run-work", "run-check"] {
    let guard = stack.store().control_lock().await;
    let outcome = RunOutcome::new(RunOutcomeKind::Success);
    stack.store().record_finish_locked(guard, &worker, run_id, outcome).await?;
  }
  let work_end = stack
    .run_events(&worker)?
    .into_iter()
    .find(|event| {
      event["type"].as_str() == Some(event_types::RUN_FINISHED)
        && event["run_id"].as_str() == Some("run-work")
    })
    .context("the work run's end is recorded")?;
  {
    let guard = stack.store().control_lock().await;
    let refs = ["run:run-work".to_string(), "review:run-check".to_string()];
    stack
      .dispatch
      .deliver_child_report_locked(
        &guard,
        &worker,
        work_end,
        "blocked",
        "CONDITIONS: mismatch",
        Some(&refs),
        Some(&manager),
      )
      .await?;
  }
  assert_eq!(stack.store().task_state(&worker)?, "open");

  stack.node_pass(&worker).await?;
  assert_eq!(stack.store().task_state(&worker)?, "archived");
  assert_eq!(child_reports(&stack, &manager)?.len(), 1);
  assert!(stack.run_records(&manager)?.is_empty(), "the parent is not woken");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn each_conclusion_completes_the_script_run_with_its_summary_and_the_check_ref()
-> anyhow::Result<()> {
  for (conclusion, lead) in [
    ("CONDITIONS: all match\n| timeout | yes |", "CONDITIONS: all match\n| timeout | yes |"),
    ("CONDITIONS: unlisted only\n- no title", "CONDITIONS: unlisted only\n- no title"),
    (
      "The scripts look right.",
      "CONDITIONS: not checked\nthe check's conclusion does not begin with one of the three CONDITIONS lines",
    ),
  ] {
    let stack = Stack::start_with(
      vec![
        script_option("fake", &result_script("scripts ran")),
        script_option("fake2", &result_script(conclusion)),
      ],
      vec!["fake2".to_string()],
    )
    .await?;
    let (reports, check_id) = script_run_checked_on(&stack, LISTED_SPEC, "fake2").await?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["outcome"], "completed");
    let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
    assert!(summary.starts_with(lead), "{summary}");
    assert!(summary.contains("scripts ran"), "the work run's report stays: {summary}");
    let refs = reports[0]["result_refs"].as_array().context("the report has refs")?;
    assert!(refs.contains(&json!(format!("review:{check_id}"))), "{refs:?}");
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_check_on_the_work_run_backend_says_so_beside_the_work_run_report() -> anyhow::Result<()>
{
  let control = tempfile::tempdir()?;
  let script = counted_result_script(control.path(), "scripts ran", MATCHING);
  let stack =
    Stack::start_with(vec![script_option("fake", &script)], vec!["fake".to_string()]).await?;
  let (reports, _) = script_run_checked_on(&stack, LISTED_SPEC, "fake").await?;
  assert_eq!(reports[0]["outcome"], "completed");
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with(MATCHING), "{summary}");
  let note =
    summary.find("ran on the work run's backend").context("the fallback note is in the summary")?;
  let report = summary.find("scripts ran").context("the work run's report is in the summary")?;
  assert!(note < report, "the fallback note stays with the check's part: {summary}");
  Ok(())
}

/// Completes a checked script run whose work run has a real worktree. Returns the repository, which owns the worktree,
/// the stack, the worktree path and the worker ID.
async fn checked_script_run_with_worktree(
  keep_worktree: bool,
) -> anyhow::Result<(SyntheticRepo, Stack, PathBuf, String)> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("scripts ran")),
      script_option("fake2", &result_script(MATCHING)),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let script_run = TaskSpec {
    task_type: Some(TaskType::ScriptRun),
    keep_worktree,
    ..implement_task(LISTED_SPEC, Some(&repo.repo))
  };
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run)).await?;
  stack.dispatch.set_executor(None);
  let branch = "task/checked-script-run";
  // The removal guard accepts a directory named after its branch.
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(branch.replace('/', "-"));
  repo.add_worktree(&worktree, branch)?;
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  stack.adapter.launch(&worker.id, "run-work")?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  Ok((repo, stack, worktree, worker.id))
}

/// Waits until no end of the session's runs is still open in this process: the state a restart
/// leaves, where a recovery pass replays every ended run.
async fn settle_open_run_ends(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let open = stack
      .run_records(session_id)?
      .iter()
      .any(|run| stack.adapter.run_end_open_for_test(session_id, &run.id));
    if !open {
      return Ok(());
    }
    anyhow::ensure!(Instant::now() < deadline, "a run end stayed open past the test deadline");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_checked_script_run_removes_its_worktree() -> anyhow::Result<()> {
  let (repo, stack, worktree, worker) = checked_script_run_with_worktree(false).await?;
  // A restart finds no run end open in the old process: the passes below replay the check run's
  // follow-up only once its end has finished. The wait comes before the worktree lock: the end's
  // own prune still needs that lock after the directory is gone.
  settle_open_run_ends(&stack, &worker).await?;
  let lock = wait_for_worktree_unregistered(&repo.repo, &worktree).await?;
  // A restart between the completion and the removal leaves the directory: the boot pass removes it.
  git(&repo.repo, &["worktree", "add", &worktree.to_string_lossy(), "task/checked-script-run"])?;
  drop(lock);
  stack
    .register(RunRecord {
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      ..synthetic_run(&worker, "other", RunKind::Work)
    })
    .await?;
  charliebot_tasks::recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert!(worktree.is_dir(), "another run still owns the checkout");
  {
    let guard = stack.store().control_lock().await;
    let outcome = RunOutcome::new(RunOutcomeKind::Success);
    stack.store().record_finish_locked(guard, &worker, "other", outcome).await?;
  }
  charliebot_tasks::recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  wait_for_worktree_unregistered(&repo.repo, &worktree).await?;
  Ok(())
}

/// `a_checked_script_run_removes_its_worktree`'s losing order, forced: the check run's end still
/// open while two recovery passes run. A pass leaves a run whose end is open to that end, so both
/// passes skip the check run and nothing removes the re-added worktree; once the end closes, the
/// next pass removes it. The check's gate script holds its process until released; the end gate
/// holds its end between the finish and the follow-up, and `after_worker_run_for_test` lands the
/// follow-up the live end owes while the end stays open, as the live end's own `after_worker_run`
/// does before it returns.
#[tokio::test]
#[ignore = "integration"]
async fn an_open_run_end_skips_the_replay_removal_until_it_closes() -> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("scripts ran")),
      script_option("fake2", &gate_script(control.path(), MATCHING)),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let script_run = TaskSpec {
    task_type: Some(TaskType::ScriptRun),
    ..implement_task(LISTED_SPEC, Some(&repo.repo))
  };
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run)).await?;
  stack.dispatch.set_executor(None);
  let branch = "task/checked-script-run";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir).join(branch.replace('/', "-"));
  repo.add_worktree(&worktree, branch)?;
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  let deadline = Instant::now() + TEST_DEADLINE;
  let check = loop {
    if let Some(run) = check_runs(&stack, &worker.id)?.into_iter().next() {
      break run;
    }
    anyhow::ensure!(Instant::now() < deadline, "the conditions check never registered");
    tokio::time::sleep(Duration::from_millis(20)).await;
  };
  wait_for_file(&control.path().join("started-1"), "the check run's start marker").await?;
  let gate = stack.adapter.hold_run_end_for_test(&check.id, RunEndPoint::AfterFinish);
  fs::write(control.path().join("release-1"), "release")?;
  tokio::time::timeout(TEST_DEADLINE, gate.reached.notified())
    .await
    .context("the check run's end never reached its gate")?;

  stack.adapter.after_worker_run_for_test(&worker.id, &check.id, "success").await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert!(stack.adapter.run_end_open_for_test(&worker.id, &check.id));
  let lock = wait_for_worktree_unregistered(&repo.repo, &worktree).await?;

  git(&repo.repo, &["worktree", "add", &worktree.to_string_lossy(), "task/checked-script-run"])?;
  drop(lock);
  stack
    .register(RunRecord {
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      ..synthetic_run(&worker.id, "other", RunKind::Work)
    })
    .await?;
  charliebot_tasks::recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert!(worktree.is_dir(), "another run still owns the checkout");
  {
    let guard = stack.store().control_lock().await;
    let outcome = RunOutcome::new(RunOutcomeKind::Success);
    stack.store().record_finish_locked(guard, &worker.id, "other", outcome).await?;
  }
  charliebot_tasks::recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert!(worktree.exists(), "an open run end let a recovery pass remove the delivered worktree");
  assert!(stack.adapter.run_end_open_for_test(&worker.id, &check.id));

  gate.released.notify_one();
  settle_open_run_ends(&stack, &worker.id).await?;
  charliebot_tasks::recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  wait_for_worktree_unregistered(&repo.repo, &worktree).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_checked_script_run_keeps_a_kept_worktree() -> anyhow::Result<()> {
  let (_repo, _stack, worktree, _) = checked_script_run_with_worktree(true).await?;
  wait_for_detached_head(&worktree).await?;
  assert!(worktree.is_dir(), "a kept worktree stays in place");
  Ok(())
}

/// A manager and its script-run worker, whose spec lists one test condition. The worker's runs use `fake` with
/// `work_script`, and the conditions check uses `fake2` with `check_script`.
async fn listed_script_run(
  work_script: &str,
  check_script: &str,
) -> anyhow::Result<(Stack, String, String)> {
  let stack = Stack::start_with(
    vec![script_option("fake", work_script), script_option("fake2", check_script)],
    vec!["fake2".to_string()],
  )
  .await?;
  let (manager, worker) = script_run_nodes(&stack, LISTED_SPEC).await?;
  Ok((stack, manager, worker))
}

fn write_pending_trigger_record(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  let path = pending_trigger_path(stack, session_id);
  fs::create_dir_all(path.parent().context("trigger directory exists")?)?;
  fs::write(path, pending_trigger_record(session_id))?;
  Ok(())
}

/// The fired trigger as the trigger owner hands it over: no pending record, and one input for the task. Returns the
/// work run that the input starts.
async fn fire_pending_trigger(
  stack: &Stack,
  session_id: &str,
  earlier_run_ids: &HashSet<String>,
) -> anyhow::Result<RunRecord> {
  fs::remove_file(pending_trigger_path(stack, session_id))?;
  stack
    .dispatch
    .admit_input(
      session_id,
      event_types::SCHEDULED_TRIGGER,
      "the scripts finished",
      "system",
      json!({"input_id": "synthetic-fired-script-trigger"}),
    )
    .await?;
  stack.dispatch.dispatch_pending(session_id).await?;
  wait_for_new_run(stack, session_id, earlier_run_ids, RunKind::Work).await
}

fn check_runs(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  Ok(
    stack
      .run_records(session_id)?
      .into_iter()
      .filter(|run| run.kind == RunKind::ConditionsCheck)
      .collect(),
  )
}

const MATCHING: &str = "CONDITIONS: all match";

#[tokio::test]
#[ignore = "integration"]
async fn a_script_run_that_waits_on_its_trigger_is_checked_after_the_next_work_run()
-> anyhow::Result<()> {
  let (stack, manager, worker) =
    listed_script_run(&result_script("scripts ran"), &result_script(MATCHING)).await?;
  write_pending_trigger_record(&stack, &worker)?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker, "run-work", LISTED_SPEC).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker, "run-work").await?, RunOutcomeKind::Success);
  stack.adapter.after_worker_run_for_test(&worker, "run-work", "success").await?;
  assert!(check_runs(&stack, &worker)?.is_empty());
  assert_eq!(stack.store().task_state(&worker)?, "open");
  assert!(pending_trigger_path(&stack, &worker).is_file());

  let next =
    fire_pending_trigger(&stack, &worker, &HashSet::from(["run-work".to_string()])).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker, &next.id).await?, RunOutcomeKind::Success);
  wait_for_conditions_check(&stack, &guard, &worker, &next.id).await?;
  wait_for_task_state(&stack, &worker, "completed").await?;
  assert_eq!(check_runs(&stack, &worker)?.len(), 1);
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_trigger_that_is_pending_when_the_check_ends_keeps_the_script_run_open()
-> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let (stack, manager, worker) = listed_script_run(
    &result_script("scripts ran"),
    &gate_script(control.path(), "CONDITIONS: mismatch"),
  )
  .await?;
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker, "run-work", LISTED_SPEC).await?;
  wait_for_file(&control.path().join("started-1"), "the first check's start marker").await?;
  write_pending_trigger_record(&stack, &worker)?;
  fs::write(control.path().join("release-1"), "release")?;
  let first = wait_for_conditions_check(&stack, &guard, &worker, "run-work").await?;
  stack.adapter.after_worker_run_for_test(&worker, &first.id, "success").await?;
  assert_eq!(stack.store().task_state(&worker)?, "open");
  assert!(child_reports(&stack, &manager)?.is_empty());

  let earlier = HashSet::from(["run-work".to_string()]);
  let next = fire_pending_trigger(&stack, &worker, &earlier).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker, &next.id).await?, RunOutcomeKind::Success);
  wait_for_file(&control.path().join("started-2"), "the second check's start marker").await?;
  fs::write(control.path().join("release-2"), "release")?;
  wait_for_conditions_check(&stack, &guard, &worker, &next.id).await?;
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  assert_eq!(reports[0]["outcome"], "completed");
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with("CONDITIONS: mismatch"), "{summary}");
  assert_eq!(check_runs(&stack, &worker)?.len(), 2);
  wait_for_task_state(&stack, &worker, "completed").await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn startup_recovery_checks_a_finished_script_run_only_without_a_pending_trigger()
-> anyhow::Result<()> {
  let (stack, manager, worker) =
    listed_script_run(&result_script("unused"), &result_script(MATCHING)).await?;
  stack.dispatch.set_executor(None);
  write_pending_trigger_record(&stack, &worker)?;
  // A work run that ended before the boot: its end is recorded, and none of its follow-up ran.
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  {
    let guard = stack.store().control_lock().await;
    let outcome = RunOutcome::new(RunOutcomeKind::Success);
    stack.store().record_finish_locked(guard, &worker, "run-work", outcome).await?;
  }
  stack.node_pass(&worker).await?;
  assert!(check_runs(&stack, &worker)?.is_empty());
  assert_eq!(stack.store().task_state(&worker)?, "open");

  fs::remove_file(pending_trigger_path(&stack, &worker))?;
  stack.node_pass(&worker).await?;
  let guard = ProcessGroupGuard::new();
  wait_for_conditions_check(&stack, &guard, &worker, "run-work").await?;
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with(MATCHING), "{summary}");
  Ok(())
}

/// The text a Codex login without credits answers, in the `error` event that the driver gives a failed turn.
const OUT_OF_CREDITS: &str =
  "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.";

/// The one report of a script-run whose check run `check_run_id` failed: completed as not checked.
fn assert_not_checked_report(reports: &[Value], check_run_id: &str) -> anyhow::Result<()> {
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with(conditions_check::NOT_CHECKED), "{summary}");
  assert!(summary.contains("the check run ended failed"), "{summary}");
  assert!(
    !summary.contains(&format!("run {check_run_id}:")),
    "the check declares no outputs: {summary}"
  );
  let refs = reports[0]["result_refs"].as_array().context("the report has refs")?;
  assert!(refs.contains(&json!(format!("run:{check_run_id}"))), "{refs:?}");
  assert!(!refs.contains(&json!(format!("review:{check_run_id}"))), "{refs:?}");
  Ok(())
}

/// A script that fails as a login out of credits does.
fn out_of_credits_script() -> String {
  format!("printf '%s\\n' '{}'; exit 1", json!({"type": "error", "message": OUT_OF_CREDITS}))
}

/// A check that fails on a login out of credits is followed by a check on the other member, which decides the delivery.
/// The spent member is skipped by the next script-run's check.
#[tokio::test]
#[ignore = "integration"]
async fn a_check_out_of_credits_runs_again_on_the_next_backend() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("scripts ran")),
      script_option("fake2", &out_of_credits_script()),
      script_option("fake3", &result_script(MATCHING)),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  let spec = format!("{LISTED_SPEC}\n## Expected Outputs\n- (none)\n");
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  let mut checks = Vec::new();
  for (worker_id, run_id) in [("worker", "run-work"), ("next-worker", "run-next")] {
    let script_run =
      TaskSpec { task_type: Some(TaskType::ScriptRun), ..implement_task(&spec, None) };
    let worker =
      stack.node(worker_id, Some(&manager.id), TaskProfile::Worker, Some(script_run)).await?;
    queue_and_launch_work(&stack, &worker.id, run_id, &spec).await?;
    assert_eq!(wait_for_run(&stack, &guard, &worker.id, run_id).await?, RunOutcomeKind::Success);
    wait_for_task_state(&stack, &worker.id, "completed").await?;
    let mut runs = check_runs(&stack, &worker.id)?;
    runs.sort_by_key(|run| run.started_at);
    checks.push(runs);
  }
  let backends = |runs: &[RunRecord]| {
    runs.iter().map(|run| run.backend.clone().unwrap_or_default()).collect::<Vec<_>>()
  };
  assert_eq!(backends(&checks[0]), ["fake2", "fake3"]);
  assert_eq!(backends(&checks[1]), ["fake3"]);
  let reports = wait_for_child_reports(&stack, &manager.id, 2).await?;
  assert_eq!(reports.len(), 2, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with(MATCHING), "{summary}");
  let refs = reports[0]["result_refs"].as_array().context("the report has refs")?;
  assert!(refs.contains(&json!(format!("review:{}", checks[0][1].id))), "{refs:?}");
  assert!(!refs.contains(&json!(format!("run:{}", checks[0][0].id))), "{refs:?}");
  Ok(())
}

/// With every selectable backend out of credits, each takes one check and the task completes once, naming the last
/// failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_check_that_every_backend_refuses_completes_the_script_run_as_not_checked_once()
-> anyhow::Result<()> {
  // The work run's backend is the last one the chain falls back to: its second run is that check.
  let control = tempfile::tempdir()?;
  let work_then_refused = format!(
    "if mkdir '{}' 2>/dev/null; then {}; else {}; fi",
    control.path().join("work-ran").display(),
    result_script("scripts ran"),
    out_of_credits_script()
  );
  let stack = Stack::start_with(
    vec![
      script_option("fake", &work_then_refused),
      script_option("fake2", &out_of_credits_script()),
      script_option("fake3", &out_of_credits_script()),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let script_run =
    TaskSpec { task_type: Some(TaskType::ScriptRun), ..implement_task(LISTED_SPEC, None) };
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run)).await?;
  stack.dispatch.set_executor(None);
  queue_and_launch_work(&stack, &worker.id, "run-work", LISTED_SPEC).await?;
  wait_for_task_state(&stack, &worker.id, "completed").await?;
  let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
  let mut checks = check_runs(&stack, &worker.id)?;
  checks.sort_by_key(|run| run.started_at);
  let backends: Vec<_> = checks.iter().map(|run| run.backend.as_deref()).collect();
  assert_eq!(backends, [Some("fake2"), Some("fake3"), Some("fake")]);
  let last = &checks[2];
  assert_not_checked_report(&reports, &last.id)?;
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.contains("backend fake: "), "{summary}");
  assert!(summary.contains(OUT_OF_CREDITS), "{summary}");
  Ok(())
}

/// A replay of a failed check completes nothing while the check that follows it is live, and a replay of one that no
/// check follows yet, as after a restart, starts that check.
#[tokio::test]
#[ignore = "integration"]
async fn a_replayed_failed_check_leaves_the_delivery_to_the_check_that_follows()
-> anyhow::Result<()> {
  let control = tempfile::tempdir()?;
  let (stack, manager, worker) =
    listed_script_run(&result_script("unused"), &gate_script(control.path(), MATCHING)).await?;
  stack.dispatch.set_executor(None);
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  // The failed check ran on a backend that is not the gated one, and its end is recorded with its error only.
  let check = RunRecord {
    backend: Some("fake".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker, "run-check", RunKind::ConditionsCheck)
  };
  stack.register(check).await?;
  let path = events_file(&stack, &worker, "run-work");
  fs::create_dir_all(path.parent().context("run directory exists")?)?;
  write_events(&path, &[json!({"type":"result","result":"scripts ran"})])?;
  for (run_id, kind, error) in [
    ("run-work", RunOutcomeKind::Success, None),
    ("run-check", RunOutcomeKind::Failed, Some(OUT_OF_CREDITS)),
  ] {
    let guard = stack.store().control_lock().await;
    let mut outcome = RunOutcome::new(kind);
    outcome.error = error.map(str::to_string);
    stack.store().record_finish_locked(guard, &worker, run_id, outcome).await?;
  }

  stack.node_pass(&worker).await?;
  wait_for_file(&control.path().join("started-1"), "the next check's start marker").await?;
  stack.node_pass(&worker).await?;
  assert_eq!(stack.store().task_state(&worker)?, "open");
  assert!(child_reports(&stack, &manager)?.is_empty());
  assert_eq!(check_runs(&stack, &worker)?.len(), 2);

  fs::write(control.path().join("release-1"), "release")?;
  wait_for_task_state(&stack, &worker, "completed").await?;
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with(MATCHING), "{summary}");
  stack.node_pass(&worker).await?;
  assert_eq!(child_reports(&stack, &manager)?.len(), 1);
  Ok(())
}

/// A server start completes an open script-run whose check already failed, and reports it once.
#[tokio::test]
#[ignore = "integration"]
async fn startup_recovery_completes_a_script_run_with_a_failed_check_once() -> anyhow::Result<()> {
  let (stack, manager, worker) =
    listed_script_run(&result_script("unused"), &result_script("unused")).await?;
  stack.dispatch.set_executor(None);
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, LISTED_SPEC).await?;
  let check = RunRecord {
    backend: Some("fake2".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker, "run-check", RunKind::ConditionsCheck)
  };
  stack.register(check).await?;
  let path = events_file(&stack, &worker, "run-work");
  fs::create_dir_all(path.parent().context("run directory exists")?)?;
  write_events(&path, &[json!({"type":"result","result":"scripts ran"})])?;
  for (run_id, kind) in
    [("run-work", RunOutcomeKind::Success), ("run-check", RunOutcomeKind::Failed)]
  {
    let guard = stack.store().control_lock().await;
    let outcome = RunOutcome::new(kind);
    stack.store().record_finish_locked(guard, &worker, run_id, outcome).await?;
  }
  for _ in 0..2 {
    stack.node_pass(&worker).await?;
    wait_for_task_state(&stack, &worker, "completed").await?;
    assert_not_checked_report(&wait_for_child_reports(&stack, &manager, 1).await?, "run-check")?;
  }
  Ok(())
}

/// A script-run whose work report declares its blocker behind a damaged character reports blocked to its manager:
/// the declared blocker owns the run's end, so the conditions check that would say mismatch never runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_script_run_blocker_behind_a_damaged_character_reports_blocked() -> anyhow::Result<()> {
  let report = "\u{FFFD}BLOCKED: the user must approve the server login";
  let (stack, manager, worker) = listed_script_run(
    &result_script(report),
    &result_script("CONDITIONS: mismatch\n| timeout | own | page timeout is 60 seconds | no |"),
  )
  .await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker, "run-work", LISTED_SPEC).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker, "run-work").await?, RunOutcomeKind::Success);
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("the blocked report has a summary")?;
  assert!(summary.starts_with(report), "{summary}");
  assert!(check_runs(&stack, &worker)?.is_empty(), "the declared blocker ends the task");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_script_run_that_lists_none_starts_no_conditions_check() -> anyhow::Result<()> {
  let spec = "## Goal\n\nRun the synthetic scripts.\n\n## Test Conditions\n\n- (none)\n";
  let stack = Stack::start_with(
    vec![
      script_option("fake", &result_script("scripts ran")),
      script_option("fake2", &result_script("unused")),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  let (manager, worker) = script_run_nodes(&stack, spec).await?;
  stack.dispatch.set_executor(None);
  let guard = ProcessGroupGuard::new();
  queue_and_launch_work(&stack, &worker, "run-work", spec).await?;
  assert_eq!(wait_for_run(&stack, &guard, &worker, "run-work").await?, RunOutcomeKind::Success);
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  assert_eq!(reports[0]["outcome"], "completed");
  assert!(check_runs(&stack, &worker)?.is_empty());
  Ok(())
}

/// A review backend that answers its turns with `answers` in order, on one conversation, and records each turn in
/// `turns`. A turn past the last answer prints nothing.
fn answering_script(turns: &Path, answers: &[&str]) -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let arms: String = answers
    .iter()
    .enumerate()
    .map(|(turn, answer)| format!("{}) {};; ", turn + 1, result_script(answer)))
    .collect();
  format!(
    "printf 'turn\\n' >> '{turns}'; printf '%s\\n' '{init}'; case $(wc -l < '{turns}') in {arms}esac",
    turns = turns.display()
  )
}

fn list_verdict_check(stack: &Stack) -> anyhow::Result<()> {
  let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
  fs::write(list, json!(["review-verdict"]).to_string())?;
  Ok(())
}

/// A review of a task without a repository tells the server its verdict. A report that states none is asked for it once
/// in the same turn: a `BLOCKED:` first line then ends the task blocked, and a second report without a verdict completes
/// it with a line that says so. The work run is never asked, and a startup replay sends no second report.
#[tokio::test]
#[ignore = "integration"]
async fn repo_less_review_without_a_verdict_is_asked_for_it_once() -> anyhow::Result<()> {
  const REFUSAL: &str = "BLOCKED: the edit drops the schedule";
  // The opening words of three real refusals that closed as completed.
  let stuck = "**Stuck:** R4 measures a different gorge from the one the binding plan row names.";
  let verdict = "**Verdict: BLOCKED. Task 5l is not landable.** The queue-cycle acceptance fails.";
  let preamble = "Review complete. Report written to `/tmp/review.md`.\n\n**BLOCKED: 7: the landing is refused.**";
  let cases: [(&[&str], &str, bool); 6] = [
    (&[stuck, REFUSAL], "blocked", false),
    (&[verdict, REFUSAL], "blocked", false),
    (&[preamble, REFUSAL], "blocked", false),
    (&["The checks pass.\n\n**VERDICT:** `clean`"], "completed", false),
    (&["BLOCKED: the edit drops the schedule\n\nVERDICT: clean"], "blocked", false),
    (&["Looks fine.", "Still looks fine."], "completed", true),
  ];
  for (answers, outcome, missing) in cases {
    let turns = NamedTempFile::new()?;
    let work_turns = NamedTempFile::new()?;
    let stack = Stack::start_with(
      vec![
        script_option("fake", &answering_script(work_turns.path(), &["implemented"])),
        script_option("fake2", &answering_script(turns.path(), answers)),
      ],
      vec!["fake".to_string(), "fake2".to_string()],
    )
    .await?;
    set_access_key(&stack)?;
    list_verdict_check(&stack)?;
    let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
    let worker = stack
      .node(
        "worker",
        Some(&manager.id),
        TaskProfile::Worker,
        Some(implement_task("write a report", None)),
      )
      .await?;
    stack.dispatch.set_executor(None);
    let guard = ProcessGroupGuard::new();
    queue_and_launch_work(&stack, &worker.id, "run-work", "write a report").await?;
    assert_eq!(
      wait_for_run(&stack, &guard, &worker.id, "run-work").await?,
      RunOutcomeKind::Success
    );
    let review_run = wait_for_review(&stack, &worker.id, "run-work").await?;
    wait_for_run(&stack, &guard, &worker.id, &review_run.id).await?;
    let reports = wait_for_child_reports(&stack, &manager.id, 1).await?;
    assert_eq!(reports[0]["outcome"], outcome, "{answers:?}");
    let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
    assert_eq!(summary.lines().any(|line| line == MISSING_NOTE), missing, "{summary}");
    if outcome == "blocked" {
      assert!(summary.contains("BLOCKED: the edit drops the schedule"), "{summary}");
      assert_ne!(stack.store().task_state(&worker.id)?, "completed");
    } else {
      wait_for_task_state(&stack, &worker.id, "completed").await?;
    }
    assert_eq!(fs::read_to_string(turns.path())?.lines().count(), answers.len(), "{answers:?}");
    assert_eq!(
      fs::read_to_string(work_turns.path())?.lines().count(),
      1,
      "the work run is not asked"
    );
    let prompt = fs::read_to_string(
      stack.store().run_dir(&worker.id, &review_run.id).join("launch_prompt.md"),
    )?;
    assert!(
      prompt.contains(&blocked_form()) && prompt.contains(CLEAN_LINE),
      "both forms are asked"
    );

    stack.node_pass(&worker.id).await?;
    let replayed = child_reports(&stack, &manager.id)?;
    assert_eq!(replayed.len(), 1, "{replayed:?}");
    assert_eq!(replayed[0]["outcome"], outcome);
  }
  Ok(())
}

/// The events of a run that a substitute answered in part, ending with `words`.
fn substituted_events(reason: &str, words: &str) -> Vec<Value> {
  let call = |model: &str, id: &str| json!({"type": "assistant", "message": {"model": model, "id": id, "content": []}});
  vec![
    call("fake-model", "m1"),
    json!({
      "type": event_types::MODEL_FALLBACK_NOTICE,
      event_types::CONFIGURED_MODEL: "fake-model",
      event_types::SERVED_MODELS: ["substitute-model"],
      event_types::FALLBACK_NOTICE_REASON: reason,
    }),
    call("substitute-model", "m2"),
    json!({"type": "result", "subtype": "success", "result": words}),
  ]
}

/// A manager and its repo-less implement worker, with no executor: the tests register the runs themselves.
async fn reporting_worker() -> anyhow::Result<(Stack, String, String)> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task("write a report", None)),
    )
    .await?;
  stack.dispatch.set_executor(None);
  Ok((stack, manager.id, worker.id))
}

/// Register one run of `worker` that ended with success after writing `events`. A review reads `reviewed`.
async fn ended_run(
  stack: &Stack,
  worker: &str,
  run_id: &str,
  reviewed: Option<&str>,
  events: &[Value],
) -> anyhow::Result<()> {
  let kind = if reviewed.is_some() { RunKind::Review } else { RunKind::Work };
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    review_of_run_id: reviewed.map(str::to_string),
    // Recovery orders the runs by their start.
    started_at: Some(UtcDateTime::now()),
    ..synthetic_run(worker, run_id, kind)
  };
  stack.register_with_task_spec(record, "write a report").await?;
  write_events(&events_file(stack, worker, run_id), events)?;
  stack.record_terminal(worker, run_id, RunOutcomeKind::Success).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_closing_report_notes_every_work_run_and_names_the_earlier_review() -> anyhow::Result<()>
{
  let (stack, manager, worker) = reporting_worker().await?;
  let said = |words: &str| vec![json!({"type": "result", "subtype": "success", "result": words})];
  ended_run(&stack, &worker, "work-1", None, &substituted_events("first", "implemented")).await?;
  ended_run(&stack, &worker, "work-2", None, &said("more")).await?;
  // A log that cannot be read: a directory in its place.
  let unreadable = events_file(&stack, &worker, "work-2");
  fs::remove_file(&unreadable)?;
  fs::create_dir(&unreadable)?;
  ended_run(&stack, &worker, "work-3", None, &substituted_events("third", "finished")).await?;
  ended_run(&stack, &worker, "review-1", Some("work-3"), &said("Your decision: finding 1?"))
    .await?;
  ended_run(&stack, &worker, "review-2", Some("work-3"), &said("Landed.")).await?;

  stack.node_pass(&worker).await?;
  let reports = wait_for_child_reports(&stack, &manager, 1).await?;
  assert_eq!(reports.len(), 1);
  let summary = reports[0]["summary"].as_str().context("the report has a summary")?;
  for run_id in ["work-1", "work-3"] {
    assert!(
      summary.contains(&format!("in place of fake-model in the work run {run_id}.")),
      "{summary}"
    );
  }
  let command =
    |run_id: &str| format!("charliebot session conclusion --session {worker} --run {run_id}");
  let beside =
    format!("{}\nEarlier review of this work: {}", command("review-2"), command("review-1"));
  assert!(summary.contains(&beside), "{summary}");
  assert_eq!(summary.matches(&command("review-1")).count(), 1, "{summary}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_second_report_does_not_tell_a_covered_run_again() -> anyhow::Result<()> {
  let (stack, manager, worker) = reporting_worker().await?;
  // The pending trigger keeps the task open after its blocked report.
  write_pending_trigger_record(&stack, &worker)?;
  ended_run(&stack, &worker, "work-1", None, &substituted_events("first", "BLOCKED: approve one"))
    .await?;
  stack.adapter.after_worker_run_for_test(&worker, "work-1", "success").await?;
  wait_for_child_reports(&stack, &manager, 1).await?;
  ended_run(&stack, &worker, "work-2", None, &substituted_events("second", "BLOCKED: approve two"))
    .await?;
  stack.adapter.after_worker_run_for_test(&worker, "work-2", "success").await?;
  let reports = wait_for_child_reports(&stack, &manager, 2).await?;
  let summary = reports[1]["summary"].as_str().context("the report has a summary")?;
  assert_eq!(summary.matches("Model:").count(), 1, "{summary}");
  assert!(summary.contains("Reason: second."), "{summary}");
  Ok(())
}
