//! The worker-run cases over the task-execution stack: a worker Run launches through
//! the adapter, its process is a `/bin/sh` script, and its delivery chain runs on the real store.
//!
//! The review spawn and follow-up of an implement Run run for real. The work and verify
//! launches are asserted here; the review launch itself, iteration and scheduled-step launches stay with their
//! owners' test files.

#[allow(dead_code)]
mod process_guard;
mod recovery_support;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::http::StatusCode;
use charliebot_agents::backend_pool;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_base::CliHost;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::{DEFAULT_COOLDOWN, LedgerEntry};
use charliebot_agents::slot_selector::{SelectionContext, format_minutes};
use charliebot_agents::test_final_stdout;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_backends::drivers::claude_code::claude_accounts::ClaudeAccountState;
use charliebot_core::RepoRoot;
use charliebot_core::config::{
  BackendOption, CallClass, CharlieBotConfig, PoolBilling, PoolConfig, PoolMember, PoolRule,
  RoutingConfig,
};
use charliebot_core::event_types;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{AgentBackend, LaunchArgs};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_shell_harness::write_executable;
use charliebot_store::metadata::{
  SessionMetadata, TaskApprover, TaskProfile, TaskSpec, TaskType, UtcDateTime,
};
use charliebot_store::run_records::{
  self, RunDisplayState, RunKind, RunOutcome, RunOutcomeKind, RunRecord,
};
use charliebot_store::run_records::{LAUNCH_TEXT_FILENAME, SNAPSHOT_FILENAME};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::write_faults::{self, Hit};
use charliebot_store::{ChatEvent, CreateTask, PatchTask, TaskCaller};
use charliebot_tasks::prompts::HANDOFF_NOTE_FILENAME;

use charliebot_tasks::{
  cold_read, cold_read_shorthand, completion, handoff, reader_vocabulary, routes, spawner_backends,
  task_sessions,
};
use process_guard::ProcessGroupGuard;
use recovery_support::{
  BACKEND_ID, BACKEND_TYPE, IMPROVE_KIND_BACKEND_TYPE, ROTATION_POOL_ID, Scripts, Stack,
  TOKEN_FIELD, WORKER_RELOAD_BACKEND_TYPE, cold_read_body, init_repo_with_origin,
  last_child_report, post_delegate, result_script, scripted_type, settle_until, synthetic_git,
  synthetic_run, task_spec_markdown, write_sitrep,
};
use serde_json::{Map, Value, json};
use serde_yaml::Mapping;
use time::{Duration as TimeDuration, OffsetDateTime};

/// The id of the priority pool that the Auto sessions of the failover tests run on.
const AUTO_POOL_ID: &str = "auto";
/// A task branch that a dispatch names as the start of a later task. Its name carries the task-branch prefix.
const TASK_BRANCH: &str = "charliebot/task-1797030682-5aa9e482";

/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// The members of the pool `pool_id`, in config order.
fn member_ids<'a>(
  cfg: &'a charliebot_core::config::CharlieBotConfig,
  pool_id: &str,
) -> Vec<&'a str> {
  cfg
    .backends
    .pool(pool_id)
    .expect("the pool is configured")
    .members
    .iter()
    .map(|member| member.backend.as_str())
    .collect()
}

/// The option's own quota bucket as the pool's ledger holds it at this instant, if it is out.
fn bucket(pool: &BackendPool, option: &str) -> anyhow::Result<Option<LedgerEntry>> {
  pool
    .ledger()
    .active(&QuotaBucketKey::Option { option_id: option.to_string() }, UtcDateTime::now())
}

/// The instant the option's own quota bucket is out until, or `None` when the option is selectable now.
fn cooled_until(pool: &BackendPool, option: &str) -> anyhow::Result<Option<OffsetDateTime>> {
  Ok(bucket(pool, option)?.map(|entry| entry.out_until.into_inner()))
}

/// The record the option's own quota bucket holds, whether or not its reset has passed. A reset that a fixed test date
/// states can lie in the past, and the record still names it.
fn recorded(pool: &BackendPool, option: &str) -> anyhow::Result<Option<LedgerEntry>> {
  pool.ledger().stored(&QuotaBucketKey::Option { option_id: option.to_string() })
}

/// The reset the option's own quota bucket records, whether or not it has passed.
fn recorded_until(pool: &BackendPool, option: &str) -> anyhow::Result<Option<OffsetDateTime>> {
  Ok(recorded(pool, option)?.map(|entry| entry.out_until.into_inner()))
}

/// Tracks every run process in a test stack and kills its process group when the test scope ends.
struct StackProcessGuard<'a> {
  stack: &'a Stack,
  groups: ProcessGroupGuard,
}

impl<'a> StackProcessGuard<'a> {
  fn new(stack: &'a Stack) -> Self {
    StackProcessGuard { stack, groups: ProcessGroupGuard::new() }
  }

  fn track_all(&self) -> anyhow::Result<()> {
    for (_, run) in self.stack.store().list_all_run_records_sync()? {
      if let (Some(pid), Some(pid_start)) = (run.pid, run.pid_start.as_deref()) {
        self.groups.track_if_start(pid, pid_start);
      }
    }
    Ok(())
  }

  async fn track_run(&self, session_id: &str, run_id: &str) -> anyhow::Result<()> {
    settle_until(|| {
      let run = self.stack.store().read_run_sync(session_id, run_id)?;
      if let Some(record) = run {
        if let (Some(pid), Some(pid_start)) = (record.pid, record.pid_start.as_deref()) {
          self.groups.track_if_start(pid, pid_start);
          Ok(true)
        } else {
          Ok(false)
        }
      } else {
        Ok(false)
      }
    })
    .await?;
    Ok(())
  }
}

impl Drop for StackProcessGuard<'_> {
  fn drop(&mut self) {
    if let Err(error) = self.track_all() {
      eprintln!("test process cleanup could not read run records: {error:#}");
    }
  }
}

/// The task spec shape: a goal and a task type, no repository.
fn spec(goal: &str, task_type: Option<TaskType>) -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown(goal),
    repo_path: None,
    base_branch: None,
    task_type,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

/// The implement task of the repository cases: a goal and the repository's base branch.
fn implement_task(repo: &Path, goal: &str) -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown(goal),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

/// A stack whose one backend option runs `scripts` in order, one per build, with the operator's access key on disk.
async fn scripted_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  stack.write_access_key()?;
  Ok(stack)
}

async fn scripted_stack_on_home(
  scripts: &Scripts,
  home: Arc<tempfile::TempDir>,
) -> anyhow::Result<Stack> {
  let stack = Stack::start_on_home(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// A worker run record on the synthetic backend, with a repository and base branch when given.
fn work_run(session_id: &str, run_id: &str, repo: Option<&Path>) -> RunRecord {
  RunRecord {
    repo_path: repo.map(|path| path.display().to_string()),
    base_branch: repo.map(|_| "main".to_string()),
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(session_id, run_id, RunKind::Work)
  }
}

/// Persist a run record with its task spec text, as a reservation does (`register_run(record, task_spec_text=...)`).
async fn register_run(
  stack: &Stack,
  record: RunRecord,
  task_spec_text: &str,
) -> anyhow::Result<RunRecord> {
  let session_id = record.session_id.clone();
  let guard = stack.store().control_lock().await;
  Ok(stack.store().register_run_locked(&guard, &session_id, record, Some(task_spec_text)).await?)
}

/// The error text of a run's events log: the first `error` event (`_read_error_event`).
fn error_text(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<String> {
  let path = stack.store().run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
  if !path.is_file() {
    return Ok(String::new());
  }
  let text = std::fs::read_to_string(path)?;
  let non_blank_lines = text.lines().filter(|line| !line.trim().is_empty());
  for line in non_blank_lines {
    let event: Value = serde_json::from_str(line)?;
    if event["type"] == "error" {
      return Ok(
        event["message"]
          .as_str()
          .or_else(|| event["content"].as_str())
          .unwrap_or_default()
          .to_string(),
      );
    }
  }
  Ok(String::new())
}

/// Why a run ended as it did, for the message of an outcome assertion: the error text of its events log, then each
/// `run_finished` fact of the run, in order.
fn end_facts(stack: &Stack, run: &RunRecord) -> anyhow::Result<String> {
  let reason = error_text(stack, &run.session_id, &run.id)?;
  let terminal: Vec<Value> = stack
    .run_event_values(&run.session_id)?
    .into_iter()
    .filter(|event| {
      event["type"] == event_types::RUN_FINISHED && event[event_types::RUN_ID] == run.id.as_str()
    })
    .collect();
  Ok(format!(
    "run {} failure reason: {reason:?}; terminal events: {}",
    run.id,
    Value::from(terminal)
  ))
}

/// Wait until a node has no run without a terminal fact (`_settle_parent`, over the durable views).
/// Waits until every run of `session_id` is terminal, the adapter drives none of them, and no input is pending on it,
/// so no launch of the test's making sits at the gate when the stack drops.
///
/// A worker run's terminal fact lands before its launch runs the after-run chain, which delivers the run's report to
/// the parent. The node therefore waits for its launches to end, so a parent settled after it holds that report.
///
/// A delivered child report schedules the parent's manager turn in the background. Its run record may not exist yet
/// when the state above already holds, so the node also waits for one manager turn per delivered report.
async fn settle_node(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  settle_until(|| {
    let events = stack.run_events(session_id)?;
    for run in stack.run_records(session_id)? {
      if run_records::terminal_outcome(&events, &run.id)?.is_none() {
        return Ok(false);
      }
    }
    if stack.adapter.drives_a_run_of_for_test(session_id) {
      return Ok(false);
    }
    if !stack.dispatch.pending_inputs(session_id)?.is_empty() {
      return Ok(false);
    }
    if stack.run_ids_of_kind(session_id, RunKind::ManagerTurn)?.len()
      < stack.child_reports(session_id)?.len()
    {
      return Ok(false);
    }
    Ok(true)
  })
  .await
}

/// A repository whose local base branch holds a commit origin lacks fails the base check before any process starts. The
/// Run lands the durable failed fact with the error as its evidence, and the parent receives the failure report.
#[tokio::test]
#[ignore = "integration"]
async fn bare_branch_base_with_unpushed_local_commit_launch_fails() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("never runs")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task(&repo, "## Goal\n\nadd a marker file\n")),
    )
    .await?;

  // One unpushed commit on the local main: origin does not have it, so the base check fails closed.
  std::fs::write(repo.join("local_only.txt"), "local work\n")?;
  synthetic_git(&repo, &["add", "-A"])?;
  synthetic_git(&repo, &["commit", "-q", "-m", "unpushed local commit"])?;
  let local_tip = synthetic_git(&repo, &["rev-parse", "main"])?;

  register_run(
    &stack,
    work_run(&worker.id, "run-work", Some(&repo)),
    "## Goal\n\nadd a marker file\n",
  )
  .await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);
  let run = stack.store().read_run_sync(&worker.id, "run-work")?.expect("the run is recorded");
  assert!(run.started_at.is_none(), "the Run never spawned");
  // The failed launch's report wakes the parent's manager turn, which may take a build from the same script queue.
  // Only a build in the worker's own run directory shows that the worker's backend started.
  let worker_run_dir = stack.store().run_dir(&worker.id, "run-work");
  assert!(
    !scripts
      .builds()
      .iter()
      .any(|build| build.launch.log_dir.as_deref() == Some(worker_run_dir.as_path())),
    "the worker's backend was never invoked"
  );
  let error = error_text(&stack, &worker.id, "run-work")?;
  assert!(error.contains("BaseBranchResolutionError"), "{error}");
  assert!(error.contains("differs from origin/main"), "{error}");
  assert!(error.contains(&local_tip[..12]), "{error}");
  assert!(!error.contains("fast-forward"), "{error}");
  // The error text is the run's evidence, never an ordinary chat row.
  let rows = stack.store().load_chat_events_sync(&worker.id)?;
  assert!(
    rows.iter().all(|row| !row.to_value().to_string().contains(&error)),
    "the error text is in no chat row"
  );
  assert!(
    !stack.store().run_dir(&worker.id, "run-work").join("launch_prompt.md").exists(),
    "no launch prompt"
  );

  // The failed launch reports to the parent through the after-run path, which runs after the terminal fact.
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  let report = stack.child_reports(&manager.id)?.pop().expect("checked above");
  assert_eq!(report["outcome"], "failed");
  assert!(
    report["summary"].as_str().unwrap_or_default().contains("differs from origin/main"),
    "{report}"
  );
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// Advance origin's main from a second clone, so the fixture's local main falls behind it
/// (`_advance_origin_from_second_clone`).
fn advance_origin(dir: &Path, origin: &Path, file: &str) -> anyhow::Result<String> {
  let second = dir.join("second");
  synthetic_git(
    dir,
    &["clone", "-q", &origin.display().to_string(), &second.display().to_string()],
  )?;
  synthetic_git(&second, &["config", "user.email", "t@example.com"])?;
  synthetic_git(&second, &["config", "user.name", "t"])?;
  std::fs::write(second.join(file), "ahead\n")?;
  synthetic_git(&second, &["add", "-A"])?;
  synthetic_git(&second, &["commit", "-q", "-m", "advance origin"])?;
  synthetic_git(&second, &["push", "-q", "origin", "main"])?;
  synthetic_git(&second, &["rev-parse", "HEAD"])
}

/// The bare base form when the shared checkout's local main is only behind origin. The Run launches anyway, its work
/// branch starts at the origin tip, and the local main ref is untouched. The review that lands the work runs on the
/// review chain, so the case asserts the work Run's launch and success.
#[tokio::test]
#[ignore = "integration"]
async fn bare_branch_base_behind_starts_from_origin_tip() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let marker = dir.path().join("cwd.txt");
  let scripts =
    Scripts::new(vec![format!("pwd > '{}'; {}", marker.display(), result_script("implemented"))]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(implement_task(&repo, "## Goal\n\nadd a marker file\n")),
    )
    .await?;

  // Origin gains a commit while the fixture's local main stays put: local main is strictly behind origin/main.
  let origin_tip = advance_origin(dir.path(), &origin, "ahead.txt")?;
  let local_main = synthetic_git(&repo, &["rev-parse", "main"])?;
  assert_ne!(local_main, origin_tip);

  register_run(
    &stack,
    work_run(&worker.id, "run-work", Some(&repo)),
    "## Goal\n\nadd a marker file\n",
  )
  .await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  let work = stack.store().read_run_sync(&worker.id, "run-work")?.expect("the run is recorded");
  let worktree = work.worktree_path.clone().expect("a repository work Run has a worktree");
  // The process starts in its worktree root, where the CLI finds the repo guide.
  assert_eq!(std::fs::read_to_string(&marker)?.trim(), worktree);
  // The work branch started at the new origin tip, never at the stale local main.
  assert_eq!(synthetic_git(Path::new(&worktree), &["rev-parse", "HEAD"])?, origin_tip);
  assert_eq!(synthetic_git(&repo, &["rev-parse", "main"])?, local_main);
  // The success wakes the parent in the background; wait for the turn it launches before the stack drops.
  settle_until(|| Ok(!stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.is_empty()))
    .await?;
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// A work run dispatched from another task's branch starts at that branch's tip, and the run records the landing
/// base of the task that owns the branch: the task branch is only the start point.
#[tokio::test]
#[ignore = "integration"]
async fn a_work_run_from_a_task_branch_starts_there_and_lands_on_main() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  seed_task_owner(&stack, &manager.id, &repo, TASK_BRANCH, "origin/main").await?;
  let mut task = implement_task(&repo, "## Goal\n\ncontinue the task branch\n");
  task.base_branch = Some(TASK_BRANCH.to_string());
  let worker = stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;
  let task_tip = push_task_branch(dir.path(), &origin, TASK_BRANCH, "task-extra.txt")?;
  // The run names no base of its own, so the task spec's base is the start, as a first run's dispatch has it.
  let run = RunRecord { base_branch: None, ..work_run(&worker.id, "run-work", Some(&repo)) };
  register_run(&stack, run, "## Goal\n\ncontinue the task branch\n").await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  let work = stack.store().read_run_sync(&worker.id, "run-work")?.expect("the run is recorded");
  let worktree = work.worktree_path.clone().expect("a repository work Run has a worktree");
  assert_eq!(
    synthetic_git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
    task_tip,
    "the work starts at the task tip"
  );
  assert_eq!(
    work.base_branch.as_deref(),
    Some("origin/main"),
    "the landing base is the default branch"
  );
  settle_until(|| Ok(!stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.is_empty()))
    .await?;
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// A task branch that is itself a continuation of `TASK_BRANCH`: a continuation of it starts here, and its owner's spec
/// names `TASK_BRANCH` as its base.
const MIDDLE_BRANCH: &str = "charliebot/task-1797031000-6b1f0c2d";

/// A task session whose work run owns `branch`: the run carries the branch name and an id that starts with the branch's
/// tag, and the session's task spec names `task_base`, the base that the owner lands on. The landing lookup reads only
/// those facts. Returns the owner session's id.
async fn seed_task_owner(
  stack: &Stack,
  manager: &str,
  repo: &Path,
  branch: &str,
  task_base: &str,
) -> anyhow::Result<String> {
  let goal = "## Goal\n\nthe owner of the task branch\n";
  let tag = branch.rsplit('-').next().expect("a task branch name ends in its run id tag");
  let task = TaskSpec { base_branch: Some(task_base.to_string()), ..implement_task(repo, goal) };
  let owner =
    stack.node(&format!("owner-{tag}"), Some(manager), TaskProfile::Worker, Some(task)).await?;
  let run_id = format!("{tag}-owner-run");
  let run = RunRecord {
    base_branch: None,
    branch_name: Some(branch.to_string()),
    ..work_run(&owner.id, &run_id, Some(repo))
  };
  register_run(stack, run, goal).await?;
  Ok(owner.id)
}

/// A continuation of `task_type` under `manager` whose task starts from `base`, with one work run that launches and
/// ends. `keep_worktree` keeps the worktree after the task completes, so a test can read a task that completes at its
/// run's end. Returns the run's terminal outcome and its record.
async fn run_continuation(
  stack: &Stack,
  manager: &str,
  repo: &Path,
  base: &str,
  task_type: TaskType,
  keep_worktree: bool,
) -> anyhow::Result<(RunOutcomeKind, RunRecord)> {
  let goal = "## Goal\n\ncontinue the task branch\n";
  let mut task =
    TaskSpec { task_type: Some(task_type), keep_worktree, ..implement_task(repo, goal) };
  task.base_branch = Some(base.to_string());
  let worker = stack.node("w", Some(manager), TaskProfile::Worker, Some(task)).await?;
  let run = RunRecord { base_branch: None, ..work_run(&worker.id, "run-work", Some(repo)) };
  register_run(stack, run, goal).await?;
  stack.adapter.launch(&worker.id, "run-work")?;
  let outcome = stack.wait_terminal(&worker.id, "run-work").await?;
  let record = stack.store().read_run_sync(&worker.id, "run-work")?.expect("the run is recorded");
  settle_until(|| Ok(!stack.run_ids_of_kind(manager, RunKind::ManagerTurn)?.is_empty())).await?;
  settle_node(stack, manager).await?;
  Ok((outcome, record))
}

/// A continuation starts at its task branch's tip and lands on the base of the task that owns the branch, which is not
/// the repository's default branch.
#[tokio::test]
#[ignore = "integration"]
async fn a_continuation_lands_on_the_base_of_the_task_that_owns_its_branch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/release"])?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  seed_task_owner(&stack, &manager.id, &repo, TASK_BRANCH, "origin/release").await?;
  let task_tip = push_task_branch(dir.path(), &origin, TASK_BRANCH, "task-extra.txt")?;

  let (outcome, work) =
    run_continuation(&stack, &manager.id, &repo, TASK_BRANCH, TaskType::Implement, false).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", end_facts(&stack, &work)?);
  let worktree = work.worktree_path.clone().expect("a repository work Run has a worktree");
  assert_eq!(
    synthetic_git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
    task_tip,
    "the work starts at the task tip"
  );
  assert_eq!(
    work.base_branch.as_deref(),
    Some("origin/release"),
    "the landing base is the owner's base, not main"
  );
  Ok(())
}

/// A script-run continuation never lands, so it starts from its task branch without an owner record: its worktree is
/// cut from the branch, and its record keeps the requested base, which no owner resolved.
#[tokio::test]
#[ignore = "integration"]
async fn a_script_run_continuation_of_a_branch_with_no_owner_record_starts_from_it()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let task_tip = push_task_branch(dir.path(), &origin, TASK_BRANCH, "task-extra.txt")?;

  let (outcome, work) =
    run_continuation(&stack, &manager.id, &repo, TASK_BRANCH, TaskType::ScriptRun, true).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", end_facts(&stack, &work)?);
  let worktree = work.worktree_path.clone().expect("a repository work Run has a worktree");
  assert_eq!(
    synthetic_git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
    task_tip,
    "the work starts at the task tip"
  );
  assert_eq!(
    work.base_branch.as_deref(),
    Some(TASK_BRANCH),
    "a task that never lands keeps the requested base"
  );
  Ok(())
}

/// A continuation of a continuation lands on the base of the root task: each owner's spec names the branch it
/// continues, and the lookup follows that chain under the same dispatcher.
#[tokio::test]
#[ignore = "integration"]
async fn a_continuation_of_a_continuation_lands_on_the_base_of_the_root_task() -> anyhow::Result<()>
{
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/release"])?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  seed_task_owner(&stack, &manager.id, &repo, TASK_BRANCH, "origin/release").await?;
  seed_task_owner(&stack, &manager.id, &repo, MIDDLE_BRANCH, TASK_BRANCH).await?;
  let middle = dir.path().join("middle");
  std::fs::create_dir_all(&middle)?;
  let middle_tip = push_task_branch(&middle, &origin, MIDDLE_BRANCH, "middle-extra.txt")?;

  let (outcome, work) =
    run_continuation(&stack, &manager.id, &repo, MIDDLE_BRANCH, TaskType::Implement, false).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", end_facts(&stack, &work)?);
  let worktree = work.worktree_path.clone().expect("a repository work Run has a worktree");
  assert_eq!(
    synthetic_git(Path::new(&worktree), &["rev-parse", "HEAD"])?,
    middle_tip,
    "the work starts at its start tip"
  );
  assert_eq!(
    work.base_branch.as_deref(),
    Some("origin/release"),
    "the landing base is the root task's base, not main"
  );
  Ok(())
}

/// A continuation whose task branch has no owner record is refused at its preparation: the run fails before any
/// worktree exists, and its error names the missing base and how to give it.
#[tokio::test]
#[ignore = "integration"]
async fn a_continuation_of_a_branch_with_no_owner_record_is_refused() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented")]);
  let stack = scripted_stack(&scripts).await?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  push_task_branch(dir.path(), &origin, TASK_BRANCH, "task-extra.txt")?;

  let (outcome, work) =
    run_continuation(&stack, &manager.id, &repo, TASK_BRANCH, TaskType::Implement, false).await?;
  assert_eq!(outcome, RunOutcomeKind::Failed, "{}", end_facts(&stack, &work)?);
  assert!(work.worktree_path.is_none(), "no worktree is prepared: {work:?}");
  let error = error_text(&stack, &work.session_id, "run-work")?;
  assert!(
    error.contains(&format!("the landing base of task branch {TASK_BRANCH} is unknown")),
    "{error}"
  );
  assert!(error.contains("--base-branch"), "the error names how to give the base: {error}");
  Ok(())
}

/// Push a task branch to origin from a second clone, with one commit of its own that main does not hold. Returns the
/// branch's tip.
fn push_task_branch(dir: &Path, origin: &Path, branch: &str, file: &str) -> anyhow::Result<String> {
  let second = dir.join("task-branch");
  synthetic_git(
    dir,
    &["clone", "-q", &origin.display().to_string(), &second.display().to_string()],
  )?;
  synthetic_git(&second, &["config", "user.email", "t@example.com"])?;
  synthetic_git(&second, &["config", "user.name", "t"])?;
  synthetic_git(&second, &["switch", "-q", "-c", branch])?;
  std::fs::write(second.join(file), "task branch\n")?;
  synthetic_git(&second, &["add", "-A"])?;
  synthetic_git(&second, &["commit", "-q", "-m", "task branch extra"])?;
  synthetic_git(&second, &["push", "-q", "origin", branch])?;
  synthetic_git(&second, &["rev-parse", "HEAD"])
}

/// A repository work run whose task names an `improve_host` runs where the improve launcher decides: the server prepares
/// no worktree for it, starts no branch, and its brief names no path under this host's worktree directory, because such
/// a path would be a place that is absent where the run executes. A run without the key keeps its worktree
/// (`bare_branch_base_behind_starts_from_origin_tip`, and the cron fires' tests in `features/cron`). The host is one
/// that does not resolve, so the launcher ends the run in ssh's failure; the venue facts hold for that launch.
#[tokio::test]
#[ignore = "integration"]
async fn a_repo_work_run_with_an_improve_host_prepares_no_worktree_and_names_none()
-> anyhow::Result<()> {
  const UNRESOLVED_HOST: &str = "synthetic-no-such-host.invalid";
  let scripts = Scripts::new(vec![result_script("worker done")]);
  let option = scripts.option(BACKEND_ID, IMPROVE_KIND_BACKEND_TYPE);
  let stack = Stack::start_with(vec![option], vec![BACKEND_ID.to_string()]).await?;
  stack.write_access_key()?;
  let process_guard = StackProcessGuard::new(&stack);
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let mut task = implement_task(&repo, "ship it");
  task.improve_host = Some(UNRESOLVED_HOST.to_string());
  let worker = stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "do the thing", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  process_guard.track_run(&worker.id, &run).await?;
  stack.wait_terminal(&worker.id, &run).await?;
  process_guard.track_all()?;

  let record = stack.store().read_run_sync(&worker.id, &run)?.expect("the run is recorded");
  assert_eq!(record.worktree_path, None, "an improve-host run prepares no worktree");
  assert_eq!(record.branch_name, None, "an improve-host run starts no branch");
  let launch =
    std::fs::read_to_string(stack.store().run_dir(&worker.id, &run).join(LAUNCH_TEXT_FILENAME))?;
  assert!(launch.contains("ship it"), "{launch}");
  let worktree_dir = stack.cfg.paths.worktree_dir.clone();
  assert!(!launch.contains(&worktree_dir), "{launch}");
  assert!(!launch.contains("charliebot/task-"), "{launch}");
  Ok(())
}

/// An interrupted run reports on the spot through the failure entry, and the report's delivery archives the worker.
#[tokio::test]
#[ignore = "integration"]
async fn an_interrupted_worker_run_reports_once_and_archives_the_worker() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("stop noted")]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("say the phrase", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "say the phrase").await?;
  stack
    .dispatch
    .finish_run(
      &worker.id,
      "run-work",
      RunOutcome { exit_code: Some(-1), ..RunOutcome::new(RunOutcomeKind::Interrupted) },
    )
    .await?;

  // The durable interrupted fact drives exactly the finish chain the live finalize runs.
  stack.adapter.after_worker_run_for_test(&worker.id, "run-work", "interrupted").await?;

  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert_eq!(outcomes, vec![json!("interrupted")]);
  let closes = stack.closes(&worker.id)?;
  assert_eq!(closes.len(), 1);
  let fact = &closes[0];
  assert_eq!(fact["outcome"], "archived");
  assert_eq!(fact["actor"], "system");
  assert_eq!(fact["request_id"], "unsuccessful:run-work");
  assert_eq!(fact["run_ids"], json!(["run-work"]));
  assert_eq!(fact["summary"], "run run-work ended interrupted; archived by the server");
  settle_node(&stack, &manager.id).await?;
  assert_eq!(
    stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len(),
    1,
    "the report woke the parent once"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_late_failure_report_is_skipped_after_worker_cancellation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("manager noted the close")]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Failed).await?;
  stack
    .completion
    .cancel_task(
      &worker.id,
      "cancel-before-report",
      "stop",
      &CallerIdentity::Operator { session_id: None },
    )
    .await?;
  let close_report_count = stack.child_reports(&manager.id)?.len();

  stack.adapter.after_worker_run_for_test(&worker.id, "run-work", "failed").await?;

  assert_eq!(close_report_count, 1);
  assert_eq!(stack.child_reports(&manager.id)?.len(), close_report_count);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn successful_work_on_a_closed_worker_does_not_register_a_review() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("manager noted the close"); 4]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("do the work", Some(TaskType::Implement))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  stack
    .completion
    .cancel_task(
      &worker.id,
      "cancel-before-review",
      "stop",
      &CallerIdentity::Operator { session_id: None },
    )
    .await?;

  stack.adapter.after_worker_run_for_test(&worker.id, "run-work", "success").await?;

  assert_eq!(
    stack.run_records(&worker.id)?.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(),
    ["run-work"]
  );
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  Ok(())
}

/// A repo-less quick edit closes completed when its work Run succeeds, spawns no review, and reports completed to the
/// parent, which takes one turn.
#[tokio::test]
#[ignore = "integration"]
async fn repo_less_quick_edit_closes_without_review() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    result_script("modified /etc/cron.d/sweep"),
    result_script("manager noted it"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("bump the host cron schedule line", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "bump the host cron schedule line")
    .await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(stack.store().task_state(&worker.id)? == "completed")).await?;
  assert!(
    stack.run_ids_of_kind(&worker.id, RunKind::Review)?.is_empty(),
    "a quick edit has no review Run"
  );
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert_eq!(
    stack.child_reports(&manager.id)?.last().expect("checked above")["outcome"],
    "completed"
  );
  settle_node(&stack, &manager.id).await?;
  assert_eq!(
    stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len(),
    1,
    "the delivered report woke the parent"
  );
  Ok(())
}

/// An upload admitted while a worker run holds its slot waits for that run's end. The continuation resumes the run's
/// native conversation, and its prompt names the upload's path.
#[tokio::test]
#[ignore = "integration"]
async fn a_follow_up_upload_on_a_worker_node_reaches_its_continuation_prompt() -> anyhow::Result<()>
{
  let dir = tempfile::tempdir()?;
  let started = dir.path().join("started");
  let gate = dir.path().join("gate");
  // The first process pins its native conversation in its raw log, then holds its slot until the gate file exists.
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let held = format!(
    "touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; printf '%s\\n' '{init}'; {}",
    started.display(),
    gate.display(),
    result_script("did the work")
  );
  let scripts = Scripts::new(vec![held, result_script("looked at the screenshot")]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("bump the host cron schedule line", Some(TaskType::QuickEdit))),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the work.", "user", json!({}))
    .await?;
  let run1 = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  settle_until(|| Ok(started.is_file())).await?;

  // Admitted while the first run holds its slot: pending at that run's end.
  let upload_path = dir.path().join("uploads").join("screenshot.png").display().to_string();
  let upload = json!({"filename": "screenshot.png", "path": upload_path});
  let admitted = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::USER,
      "see attached",
      "user",
      json!({"uploaded_files": [upload]}),
    )
    .await?;
  std::fs::write(&gate, "")?;
  assert_eq!(stack.wait_terminal(&worker.id, &run1).await?, RunOutcomeKind::Success);

  settle_until(|| Ok(stack.run_ids_of_kind(&worker.id, RunKind::Work)?.len() == 2)).await?;
  let run2 = stack
    .run_ids_of_kind(&worker.id, RunKind::Work)?
    .into_iter()
    .find(|id| *id != run1)
    .expect("checked above");
  assert_eq!(stack.wait_terminal(&worker.id, &run2).await?, RunOutcomeKind::Success);
  let record =
    stack.store().read_run_sync(&worker.id, &run2)?.expect("the continuation is recorded");
  let admitted_id = admitted["id"].as_str().expect("an admitted input has an id");
  assert_eq!(record.input_event_ids, vec![admitted_id.to_string()]);
  let builds = scripts.builds();
  // The scripted type resumes by CLI flag, so the held native id reaches the continuation as `--resume <id>`
  // (`RuntimeHooks::resume_parts`); the case reads the same id from its `resume_session_id` keyword.
  assert_eq!(builds[1].launch.extra_flags, ["--resume", "native-1"]);
  assert!(builds[1].prompt_contains(&upload_path), "the continuation prompt names the upload");
  Ok(())
}

/// A worker that a user message reopens after its archive resumes the native conversation of its last run, and works
/// on the branch that run committed to. The first run's worktree is removed first, so the reopened run attaches a new
/// worktree of the branch. The scripted backend keeps no memory, so the case shows the resume flag and the branch's
/// last commit, not the model's recall of the commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_reopened_worker_resumes_its_conversation_and_its_branch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let commit = concat!(
    "printf 'one\\n' > reopened.txt && git add reopened.txt && ",
    "git -c user.name=Test -c user.email=test@example.invalid commit -qm 'work one'"
  );
  // Build order: the work run, its review (which ends without landing, so the server archives the worker), the manager
  // turn that receives the blocked report, then the reopened run.
  let scripts = Scripts::new(vec![
    format!("{commit}; printf '%s\\n' '{init}'; {}", result_script("committed one change")),
    result_script("review: no findings"),
    result_script("noted the blocked review"),
    result_script("continued the branch"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let goal = "## Goal\n\nadd the first change\n";
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(implement_task(&repo, goal)))
    .await?;
  register_run(&stack, work_run(&worker.id, "first-run", Some(&repo)), goal).await?;
  stack.adapter.launch(&worker.id, "first-run")?;
  assert_eq!(stack.wait_terminal(&worker.id, "first-run").await?, RunOutcomeKind::Success);
  settle_node(&stack, &worker.id).await?;
  let first =
    stack.store().read_run_sync(&worker.id, "first-run")?.expect("the first run is recorded");
  assert_eq!(first.native_session_id.as_deref(), Some("native-1"));
  let first_worktree = first.worktree_path.clone().expect("a repository work run has a worktree");
  let last_commit = synthetic_git(Path::new(&first_worktree), &["rev-parse", "HEAD"])?;

  synthetic_git(&repo, &["worktree", "remove", "--force", first_worktree.as_str()])?;
  assert_eq!(
    stack.store().task_state(&worker.id)?,
    "archived",
    "the server archived the worker after its review"
  );
  stack.dispatch.reopen_chain_for_input(&worker.id, "reopen-by-message", "user message").await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Continue the work.", "user", json!({}))
    .await?;
  let run2 = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  let outcome = stack.wait_terminal(&worker.id, &run2).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &worker.id, &run2)?);

  let second =
    stack.store().read_run_sync(&worker.id, &run2)?.expect("the reopened run is recorded");
  assert_eq!(
    second.branch_name, first.branch_name,
    "the reopened run works on the branch of its last run"
  );
  let builds = scripts.builds();
  assert_eq!(builds[3].launch.extra_flags, ["--resume", "native-1"], "the conversation resumes");
  assert!(
    !builds[3].prompt_contains("fresh native conversation"),
    "no handoff says the conversation restarted"
  );
  assert!(
    !builds[3].prompt_contains("[Branch note"),
    "the branch is kept, so no note says it is gone"
  );
  let second_worktree = second.worktree_path.clone().expect("the reopened run has a worktree");
  assert_eq!(
    synthetic_git(Path::new(&second_worktree), &["rev-parse", "HEAD"])?,
    last_commit,
    "the run starts at the last commit of the old conversation"
  );
  Ok(())
}

/// A run's persisted prompt snapshot (`_snapshot_of`).
fn snapshot_of(record: &RunRecord) -> anyhow::Result<Value> {
  let path = record
    .prompt_snapshot_ref
    .as_deref()
    .ok_or_else(|| anyhow::anyhow!("run {} has no snapshot", record.id))?;
  Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

/// The `source_ref` of every source in a snapshot's blocks.
fn snapshot_source_refs(snapshot: &Value) -> Vec<String> {
  snapshot["blocks"]
    .as_array()
    .into_iter()
    .flatten()
    .flat_map(|block| block["sources"].as_array().into_iter().flatten())
    .filter_map(|source| source["source_ref"].as_str().map(str::to_string))
    .collect()
}

/// A script-run work launch and a verify launch ride the same assembler with their own contracts. The work launch
/// carries the worker contract, the goal and the input in its launch text, and a repository sandbox; the verify launch
/// carries the verify contract only.
///
/// A verify report with no `RESULT:` line puts its backend out for the default cooldown, and a manager input that finds
/// its only backend out stays pending until the recovery. The verify script ends on that line, and the manager's turn
/// on the first report settles before the verify run starts, so the verify run is the one that takes that script.
#[tokio::test]
#[ignore = "integration"]
async fn worker_run_kinds_deliver_snapshot_bytes_and_task_context() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    result_script("worker done"),
    result_script("report noted"),
    result_script("verified\nRESULT: clean"),
    result_script("report noted"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let process_guard = StackProcessGuard::new(&stack);
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let script_task = TaskSpec {
    goal: "ship it".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: None,
    task_type: Some(TaskType::ScriptRun),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let worker = stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(script_task)).await?;

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "do the thing", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  process_guard.track_run(&worker.id, &run).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  let record = stack.store().read_run_sync(&worker.id, &run)?.expect("the run is recorded");
  let snapshot = snapshot_of(&record)?;
  let joined = snapshot["blocks"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|block| block["text"].as_str())
    .collect::<Vec<_>>()
    .join("\n\n");
  let builds = scripts.builds();
  assert_eq!(
    builds[0].launch.instructions_content.as_deref(),
    Some(joined.as_str()),
    "the launch gets the snapshot bytes"
  );
  let refs = snapshot_source_refs(&snapshot);
  assert!(refs.iter().any(|source| source == "prompts/worker.md"), "{refs:?}");
  assert!(!refs.iter().any(|source| source == "prompts/task_manager.md"), "{refs:?}");
  let launch_text =
    std::fs::read_to_string(stack.store().run_dir(&worker.id, &run).join("launch_prompt.md"))?;
  assert!(launch_text.contains("ship it"), "the goal is in the launch text");
  assert!(launch_text.contains("do the thing"), "the input is in the launch text");
  assert!(
    launch_text.contains("isolated sandbox"),
    "the script-run bindings context is in the launch text"
  );
  assert!(
    !launch_text.contains("This is a script-run task"),
    "that rule is managed, not launch text"
  );
  // A repository script-run task gets its sandbox worktree, recorded on the Run.
  assert!(record.worktree_path.is_some(), "the repository sandbox is recorded");
  assert!(record.branch_name.is_some(), "the sandbox branch is recorded");

  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;

  // The verify contract: the verify task's managed block, and no worker contract.
  let verify_task = TaskSpec {
    goal: "verify it".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::Verify),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let verify = stack.node("v", Some(&manager.id), TaskProfile::Worker, Some(verify_task)).await?;
  stack
    .dispatch
    .admit_input(&verify.id, event_types::USER, "verify the result", "user", json!({}))
    .await?;
  let verify_run = launched_run_id(&stack.dispatch.dispatch_pending(&verify.id).await?)?;
  process_guard.track_run(&verify.id, &verify_run).await?;
  assert_eq!(stack.wait_terminal(&verify.id, &verify_run).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  let verify_record =
    stack.store().read_run_sync(&verify.id, &verify_run)?.expect("the verify run is recorded");
  let verify_refs = snapshot_source_refs(&snapshot_of(&verify_record)?);
  assert!(verify_refs.iter().any(|source| source == "prompts/verify.md"), "{verify_refs:?}");
  assert!(!verify_refs.iter().any(|source| source == "prompts/worker.md"), "{verify_refs:?}");
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 2)).await?;
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// A repository whose local base is ahead of origin fails worktree preparation after the Run was admitted. The Run
/// lands its durable failed fact with the actual error as evidence in its own events log, and the parent receives a
/// failure report naming it. The report's delivery archives the worker.
#[tokio::test]
#[ignore = "integration"]
async fn worktree_preparation_failure_lands_failed_run_and_reports_to_parent() -> anyhow::Result<()>
{
  let stack = Stack::start(
    r#"printf '%s\n' '{"type":"result","subtype":"success","result":"failure noted"}'"#,
  )
  .await?;
  stack.write_access_key()?;
  let dir = tempfile::tempdir()?;
  let root = dir.path().join("prep-fail");
  std::fs::create_dir_all(&root)?;
  let (repo, _origin) = init_repo_with_origin(&root)?;
  // The failure's exact shape: the local base branch is ahead of origin.
  std::fs::write(repo.join("local.txt"), "local work\n")?;
  synthetic_git(&repo, &["add", "."])?;
  synthetic_git(&repo, &["commit", "-q", "-m", "local-only"])?;

  let parent = stack.node("delegate-parent", None, TaskProfile::Manager, None).await?;
  // The user message authorizes takeoff without launching a manager turn: the turn waits for the delegation's report.
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(
      &parent.id,
      event_types::USER,
      "Take off and delegate the phrase task.",
      "user",
      json!({}),
    )
    .await?;
  stack.dispatch.set_executor(Some(stack.adapter.clone()));

  let router = charliebot_tasks::routes::routes(&stack.tasks);
  let body = json!({
    "session_id": parent.id,
    "description": task_spec_markdown("## Goal\n\nsay the phrase"),
    "task_type": "quick-edit",
    "keep_worktree": false,
    "repo_path": repo.display().to_string(),
    "base_branch": "main",
  });
  let (status, delegated) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id =
    delegated["session_id"].as_str().expect("delegate returns a child session id").to_string();
  let run_id = delegated["run_id"].as_str().expect("delegate returns the first run id").to_string();

  assert_eq!(stack.wait_terminal(&child_id, &run_id).await?, RunOutcomeKind::Failed);
  let run = stack.store().read_run_sync(&child_id, &run_id)?.expect("the run is recorded");
  assert!(run.pid.is_none(), "the process never started; the failure is a launch failure");
  assert!(
    run.events_ref.as_deref().is_some_and(|path| path.ends_with("events.jsonl")),
    "the evidence ref is set: {run:?}"
  );
  let error = error_text(&stack, &child_id, &run_id)?;
  assert!(
    error.contains("differs from origin/main"),
    "the evidence names the actual error: {error}"
  );

  settle_until(|| Ok(!stack.child_reports(&parent.id)?.is_empty())).await?;
  let report = stack.child_reports(&parent.id)?.pop().expect("checked above");
  assert_eq!(report["outcome"], "failed");
  assert!(
    report["summary"].as_str().unwrap_or_default().contains("differs from origin/main"),
    "{report}"
  );
  settle_until(|| Ok(stack.store().task_state(&child_id)? == "archived")).await?;
  assert_eq!(
    stack.child_reports(&parent.id)?.len(),
    1,
    "the failed-before-start report is the only one"
  );
  let closes = stack.closes(&child_id)?;
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "archived");
  assert_eq!(closes[0]["actor"], "system");
  assert_eq!(closes[0]["request_id"], format!("unsuccessful:{run_id}"));
  assert_eq!(closes[0]["run_ids"], json!([run_id]));
  settle_node(&stack, &parent.id).await?;
  Ok(())
}

/// A manager turn's stored snapshot reads on after its rule body is deleted, and an explicit retry is a new Run that
/// assembles from the current sources.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_after_rule_deletion_uses_the_original_snapshot() -> anyhow::Result<()> {
  let stack =
    Stack::start(r#"printf '%s\n' '{"type":"result","subtype":"success","result":"turn"}'"#)
      .await?;
  stack.write_access_key()?;
  let guard = ProcessGroupGuard::new();
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let rule = PatchTask {
    name: None,
    task_parent_id: None,
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: Some(Some("original rule\n".to_string())),
    approver: None,
  };
  stack.store().patch_task(&manager.id, rule, TaskCaller::Operator, &*stack.dispatch).await?;
  stack.dispatch.admit_input(&manager.id, event_types::USER, "go", "user", json!({})).await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&manager.id).await?)?;
  settle_until(|| {
    Ok(stack.store().read_run_sync(&manager.id, &run)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let pid = stack
    .store()
    .read_run_sync(&manager.id, &run)?
    .and_then(|run| run.pid)
    .expect("the turn records its pid");
  guard.track(pid);
  assert_eq!(stack.wait_terminal(&manager.id, &run).await?, RunOutcomeKind::Success);

  let record = stack.store().read_run_sync(&manager.id, &run)?.expect("the run is recorded");
  let stored = snapshot_of(&record)?;
  let texts: Vec<&str> = stored["blocks"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|block| block["text"].as_str())
    .collect();
  assert!(
    texts.iter().any(|text| text.contains("original rule")),
    "the snapshot carries the rule body"
  );

  // The rule body is deleted afterwards; the Run's stored snapshot still reads.
  let node_ref = stack
    .store()
    .load_task_meta(&manager.id)
    .await?
    .node_prompt_ref
    .expect("the node rule is stored");
  let body = stack.cfg.charliebot_home.join("prompt_bodies").join(format!("{node_ref}.md"));
  std::fs::remove_file(&body)?;
  assert_eq!(snapshot_of(&record)?, stored);

  // An explicit retry is a new Run with the current sources: the body is rewritten first, then the retry assembles.
  std::fs::write(&body, "rewritten rule\n")?;
  let retry = task_sessions::create_retry(
    stack.store(),
    &stack.cfg,
    &manager.id,
    "retry-1",
    &run,
    None,
    None,
  )
  .await?;
  assert_ne!(retry.id, run);
  Ok(())
}

/// A worker Run whose backend cannot be resolved fails at launch, and no manager-turn launch notice is written for it.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_launch_failure_writes_no_turn_launch_error() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("bump the host cron schedule line", Some(TaskType::QuickEdit))),
    )
    .await?;
  let run = RunRecord {
    backend: Some("not-configured".to_string()),
    ..work_run(&worker.id, "run-work", None)
  };
  register_run(&stack, run, "bump the host cron schedule line").await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);
  let notices: Vec<Value> = stack
    .store()
    .load_chat_events_sync(&worker.id)?
    .into_iter()
    .chain(stack.run_events(&worker.id)?)
    .filter(|event| event["source"].as_str() == Some("turn_launch"))
    .map(|event| event.to_value())
    .collect();
  assert!(notices.is_empty(), "a worker launch writes no turn launch notice: {notices:?}");
  Ok(())
}

/// A worker run whose error result names a rejection and whose stderr carries only a model warning: the run's failure
/// row carries the result text, not the warning.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_run_reports_its_error_result_instead_of_the_stderr_tail() -> anyhow::Result<()> {
  let result = json!({
    "type": event_types::RESULT,
    "subtype": "success",
    "is_error": true,
    "api_error_status": 402,
    "result": "API Error: 402 the upstream rejected the request",
  });
  let warning = "[synthetic:model_warning] {\"model\":\"synthetic-model\"}";
  let script = script_lines(&[result], &format!("printf '%s\\n' '{warning}' >&2; exit 1"));
  let scripts = Scripts::new(vec![script, result_script("report consumed")]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);
  let log = run_log(&stack, &worker.id, "run-work")?;
  let failure_rows: Vec<&str> = log
    .iter()
    .filter(|event| event["type"] == event_types::ERROR)
    .filter_map(|event| event["content"].as_str())
    .collect();
  assert_eq!(
    failure_rows,
    ["API Error: 402 the upstream rejected the request"],
    "one failure row carries the result"
  );
  let run =
    stack.store().read_run_sync(&worker.id, "run-work")?.context("the failed run is recorded")?;
  assert_eq!(run.exit_code, Some(1), "{run:?}");
  assert_eq!(
    run.error.as_deref(),
    Some("API Error: 402 the upstream rejected the request"),
    "{run:?}"
  );
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// The first `run_id` of a dispatch decision that launched.
fn launched_run_id(decision: &Value) -> anyhow::Result<String> {
  Ok(
    decision["run_id"]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the dispatch names no run: {decision}"))?
      .to_string(),
  )
}

/// The `run_finished` write of a successful worker run fails out of space. The end-landing retry drains the run from
/// its raw log and lands the end record, the parent gets exactly one completed report, and no second process starts.
#[tokio::test]
#[ignore = "integration"]
async fn worker_run_finished_enospc_retries_and_lands_without_restart() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = scripted_stack(&scripts).await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::RUN_FINISHED,
    &[worker.id.as_str()],
    1,
    libc::ENOSPC,
  );

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let run_id = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  assert_eq!(
    fault.hits(),
    [Hit::Failed, Hit::Written],
    "one failed write; the retry's write landed"
  );
  assert_eq!(stack.store().busy_since(&worker.id), None, "the dead process's busy timer is closed");

  // The task's type is unset, so the worker takes the non-implement branch: no review, and the completion follow-up
  // closes it with one completed report.
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert_eq!(outcomes, vec![json!("completed")], "success-based, once");
  assert!(stack.adapter.landing_retry_nodes().is_empty(), "a clean round ended the retry task");
  let work_prompts =
    scripts.builds().iter().filter(|build| build.prompt_contains("Start the task.")).count();
  assert_eq!(work_prompts, 1, "one process: the retry drained, never relaunched");
  Ok(())
}

/// A worker whose task record leaves the task type unset takes the non-implement branch: its success spawns no review,
/// and the completion follow-up closes it with one completed report.
#[tokio::test]
#[ignore = "integration"]
async fn unset_task_type_success_takes_the_non_implement_branch() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done")]);
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let run_id = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert_eq!(outcomes, vec![json!("completed")]);
  assert!(
    stack.run_ids_of_kind(&worker.id, RunKind::Review)?.is_empty(),
    "no review run is spawned"
  );
  Ok(())
}

/// A successful run's delivery write fails out of space. The end record is already on disk, the retry delivers the
/// success-based report exactly once, and the run's live end time survives the retry.
#[tokio::test]
#[ignore = "integration"]
async fn parent_report_enospc_retry_delivers_report_once() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = scripted_stack(&scripts).await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::CHILD_REPORT,
    &[manager.id.as_str()],
    1,
    libc::ENOSPC,
  );

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let run_id = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  // The retry's re-delivery is asynchronous with the live finish: wait for the one report.
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  assert_eq!(
    fault.hits(),
    [Hit::Failed, Hit::Written],
    "the live delivery failed; the retry's landed"
  );
  let ended_at = stack.store().read_run_sync(&worker.id, &run_id)?.and_then(|run| run.ended_at);
  assert!(ended_at.is_some());
  settle_node(&stack, &manager.id).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert_eq!(outcomes, vec![json!("completed")], "success-based, once");
  let fresh = stack.store().read_run_sync(&worker.id, &run_id)?.and_then(|run| run.ended_at);
  assert_eq!(fresh, ended_at, "the retry kept the live end time");
  assert!(stack.adapter.landing_retry_nodes().is_empty());
  Ok(())
}

/// A floor that refuses every launch: far above any disk, so each queued run waits.
const LOW_FLOOR_GIB: i64 = 1_000_000_000;

/// The GiB a start reserves, as `WORKER_RUN_START_RESERVE_GIB` in `disk.rs` sets it: the headroom arithmetic of the
/// tests counts each start at this size.
const START_RESERVE_GIB: f64 = 0.5;

/// The free GiB of the test home's filesystem. The multi-run tests split it into floors.
fn free_gib(stack: &Stack) -> anyhow::Result<f64> {
  let stat = nix::sys::statvfs::statvfs(stack.home.path())?;
  let free = stat.blocks_available() as f64 * stat.fragment_size() as f64 / 1024f64.powi(3);
  anyhow::ensure!(free >= 4.0, "the test disk needs 4 GiB free, has {free:.1}");
  Ok(free)
}

/// The first hold time of a held run, the instant its wait for the parent's report is measured from.
fn held_since(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<UtcDateTime> {
  stack
    .store()
    .read_run_sync(session_id, run_id)?
    .and_then(|run| run.held_since)
    .context("a held run is stamped with its first hold")
}

/// The instant `minutes` after `claimed`: a pass at that instant measures the run's wait from its claim.
fn minutes_after(claimed: UtcDateTime, minutes: i64) -> UtcDateTime {
  UtcDateTime::from(claimed.into_inner() + TimeDuration::minutes(minutes))
}

/// The wait reports the manager received.
fn waiting_reports(stack: &Stack, manager_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .child_reports(manager_id)?
      .into_iter()
      .filter(|report| report["outcome"] == json!("waiting"))
      .collect(),
  )
}

/// Below the disk threshold a queued worker run waits in its queue: no stop request, no withheld fact and no report to
/// the parent, and it shows as queued. The held-run pass starts the run once, and a later pass starts nothing.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_holds_queued_worker_run_and_starts_it_once_when_space_returns()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the queued run is recorded");
  assert!(run.pid.is_none(), "no process, stays queued");
  assert!(
    !stack
      .run_events(&worker.id)?
      .iter()
      .any(|event| event["type"] == event_types::RUN_STOP_REQUESTED)
  );
  assert_eq!(stack.store().run_display_state(&worker.id, &run_id)?, RunDisplayState::Queued);
  assert!(withheld_reason(&stack, &worker.id)?.is_none(), "no withheld fact while held");
  assert!(stack.child_reports(&manager.id)?.is_empty(), "no report while held");
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    0,
    "the worker never reached its backend"
  );

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, &run_id), 1, "the held run starts once");
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// A queued review run waits for the headroom as a work run does: it starts once when the space returns.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_holds_queued_review_run_and_starts_it_once_when_space_returns()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("review done"), result_script("report consumed")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  // The work run's terminal fact without the dispatcher's follow-up, which would close the task before the review.
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker.id, "run-review", RunKind::Review)
  };
  stack.register(review).await?;
  let key = (worker.id.clone(), "run-review".to_string());
  stack.dispatch.dispatch_pending(&worker.id).await?;
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;

  let run = stack
    .store()
    .read_run_sync(&worker.id, "run-review")?
    .expect("the queued review run is recorded");
  assert!(run.pid.is_none(), "the held review run has no process");
  assert_eq!(stack.store().run_display_state(&worker.id, "run-review")?, RunDisplayState::Queued);
  assert!(withheld_reason(&stack, &worker.id)?.is_none(), "no withheld fact while held");
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, "run-review"), 0);

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  let outcome = stack.wait_terminal(&worker.id, "run-review").await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &worker.id, "run-review")?);
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, "run-review"),
    1,
    "the held review run starts once"
  );
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// A repository-less script run takes no place behind the held runs. With an older implement run held at the configured
/// floor, the script run starts on its own floor and reserve, and the implement run stays held until the floor lifts.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_starts_a_repo_less_script_run_while_an_older_implement_run_waits()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    result_script("script done"),
    result_script("work done"),
    result_script("report consumed"),
    result_script("report consumed"),
  ]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let implement = stack
    .node("implement", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let implement_run = hold_worker_run(&stack, &implement.id).await?;
  let script = stack
    .node(
      "script",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("clean up the disk", Some(TaskType::ScriptRun))),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&script.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let script_run = launched_run_id(&stack.dispatch.dispatch_pending(&script.id).await?)?;
  let outcome = stack.wait_terminal(&script.id, &script_run).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &script.id, &script_run)?);
  process_guard.track_all()?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &script.id, &script_run),
    1,
    "the script run starts once"
  );
  assert!(
    stack.adapter.held_runs().contains(&(implement.id.clone(), implement_run.clone())),
    "the older implement run still waits"
  );
  assert_eq!(
    builds_of_run(&stack, &scripts, &implement.id, &implement_run),
    0,
    "the implement run stays queued"
  );

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  let outcome = stack.wait_terminal(&implement.id, &implement_run).await?;
  assert_eq!(
    outcome,
    RunOutcomeKind::Success,
    "{}",
    error_text(&stack, &implement.id, &implement_run)?
  );
  process_guard.track_all()?;
  Ok(())
}

/// A repository-less script run held at 1 GiB free waits below its 2 GiB floor, then starts in a later held-run
/// pass once its floor and its reserve are free. The older implement run stays held: 5 GiB is below the configured
/// 10 GiB floor.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_repo_less_script_run_held_at_one_gib_starts_in_a_later_pass()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("script done"), result_script("report consumed")]);
  // The configured floor is the default 10 GiB, so the implement run is held at both readings below.
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    10,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let implement = stack
    .node("implement", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  stack.set_free_disk_gib(1.0);
  let implement_run = hold_worker_run(&stack, &implement.id).await?;
  let script = stack
    .node(
      "script",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("clean up the disk", Some(TaskType::ScriptRun))),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&script.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let script_run = launched_run_id(&stack.dispatch.dispatch_pending(&script.id).await?)?;
  let script_key = (script.id.clone(), script_run.clone());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&script_key))).await?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &script.id, &script_run),
    0,
    "held at 1 GiB, the script run never starts"
  );

  stack.set_free_disk_gib(5.0);
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  let outcome = stack.wait_terminal(&script.id, &script_run).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &script.id, &script_run)?);
  process_guard.track_all()?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &script.id, &script_run),
    1,
    "the script run starts once"
  );
  assert!(
    stack.adapter.held_runs().contains(&(implement.id.clone(), implement_run.clone())),
    "the older implement run stays held"
  );
  assert_eq!(
    builds_of_run(&stack, &scripts, &implement.id, &implement_run),
    0,
    "the implement run never starts"
  );
  Ok(())
}

/// The runs that build, edit or review a repository keep the configured floor, and so does a script-run task that names a
/// repository. At a floor that refuses each of them, each stays queued with no process.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_holds_an_implement_a_review_and_a_script_run_with_a_repo_at_the_configured_floor()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let implement = stack
    .node("implement", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let implement_run = hold_worker_run(&stack, &implement.id).await?;
  let review = stack
    .node("review", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let review_run = register_queued_run_of_kind(&stack, &review.id, RunKind::Review).await?;
  stack.dispatch.dispatch_pending(&review.id).await?;
  settle_until(|| Ok(stack.adapter.held_runs().contains(&(review.id.clone(), review_run.clone()))))
    .await?;
  let repo_script = stack
    .node(
      "repo-script",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(TaskSpec {
        repo_path: Some(stack.home.path().display().to_string()),
        base_branch: Some("main".to_string()),
        ..spec("clean up the repo", Some(TaskType::ScriptRun))
      }),
    )
    .await?;
  // A queued run names no repo until its worktree exists, so the run stays as a fresh one records it.
  let repo_run = "run-repo-script";
  register_run(&stack, work_run(&repo_script.id, repo_run, None), "clean up the repo").await?;
  stack.dispatch.dispatch_pending(&repo_script.id).await?;
  let repo_key = (repo_script.id.clone(), repo_run.to_string());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&repo_key))).await?;

  for (name, session_id, run_id) in [
    ("implement", implement.id.as_str(), implement_run.as_str()),
    ("review", review.id.as_str(), review_run.as_str()),
    ("script run with a repo", repo_script.id.as_str(), repo_run),
  ] {
    let run = stack.store().read_run_sync(session_id, run_id)?.expect("the queued run is recorded");
    assert!(run.pid.is_none(), "{name}: the held run has no process");
    assert_eq!(
      builds_of_run(&stack, &scripts, session_id, run_id),
      0,
      "{name}: the run never reached its backend"
    );
  }
  process_guard.track_all()?;
  Ok(())
}

/// A manager turn takes no disk check: at a floor that refuses every worker run, the manager's turn launches and succeeds.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_never_holds_a_manager_turn() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("turn done")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let turn = launched_run_id(&stack.dispatch.dispatch_pending(&manager.id).await?)?;
  let outcome = stack.wait_terminal(&manager.id, &turn).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &manager.id, &turn)?);
  assert!(
    !stack.adapter.held_runs().contains(&(manager.id.clone(), turn.clone())),
    "a manager turn is never held"
  );
  process_guard.track_all()?;
  Ok(())
}

/// A refused launch of each worker run kind leaves the run queued in an open task: no process, no stop request and no
/// withheld fact. The four kinds share one held-run path, so this one pass checks each of them.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_refused_launch_of_each_worker_kind_stays_queued_in_an_open_task()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  for (kind, name) in [
    (RunKind::Work, "work"),
    (RunKind::Review, "review"),
    (RunKind::Iteration, "iteration"),
    (RunKind::ScheduledStep, "step"),
  ] {
    let worker = stack
      .node(name, Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
      .await?;
    let run_id = register_queued_run_of_kind(&stack, &worker.id, kind).await?;
    stack.dispatch.dispatch_pending(&worker.id).await?;
    let key = (worker.id.clone(), run_id.clone());
    settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;

    let run =
      stack.store().read_run_sync(&worker.id, &run_id)?.expect("the queued run is recorded");
    assert!(run.pid.is_none(), "{name}: the held run has no process");
    assert_eq!(
      stack.store().node_state(&worker.id)?.task_state()?,
      "open",
      "{name}: the task stays open"
    );
    assert_eq!(
      stack.store().run_display_state(&worker.id, &run_id)?,
      RunDisplayState::Queued,
      "{name}"
    );
    let stop_requested = stack
      .run_events(&worker.id)?
      .iter()
      .any(|event| event["type"] == event_types::RUN_STOP_REQUESTED);
    assert!(!stop_requested, "{name}: no stop request");
    assert!(withheld_reason(&stack, &worker.id)?.is_none(), "{name}: no withheld fact");
  }
  process_guard.track_all()?;
  Ok(())
}

/// A launch without launch text of a run that a sequence awaits, as a failover retry of a sequence run is, is held for
/// the headroom like any other launch. The run stays queued in its open task, and the hold keeps its launch entry.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_holds_an_awaited_run_launched_without_text() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("iteration", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = "run-failover-retry";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    sequence_ref: Some(charliebot_store::run_records::SequenceRef {
      kind: "improve".to_string(),
      owner_ref: "synthetic-owner".to_string(),
      position: 0,
    }),
    ..synthetic_run(&worker.id, run_id, RunKind::Iteration)
  };
  register_run(&stack, record, "do the work").await?;
  stack.adapter.launch(&worker.id, run_id)?;
  let key = (worker.id.clone(), run_id.to_string());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;

  let run = stack.store().read_run_sync(&worker.id, run_id)?.expect("the retry run is recorded");
  assert!(run.pid.is_none(), "the held retry has no process");
  assert_eq!(stack.store().node_state(&worker.id)?.task_state()?, "open", "the task stays open");
  assert_eq!(stack.store().run_display_state(&worker.id, run_id)?, RunDisplayState::Queued);
  assert!(withheld_reason(&stack, &worker.id)?.is_none(), "no withheld fact");
  process_guard.track_all()?;
  Ok(())
}

/// A user's stop of a held run ends it in its open task. The held-run pass launches the stopped run once, and that
/// launch is withheld by the stop, which records the withhold on the task, as a stopped queued run's launch does.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_of_a_held_run_is_withheld_by_the_stop() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("work", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = register_queued_run_of_kind(&stack, &worker.id, RunKind::Work).await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  let key = (worker.id.clone(), run_id.clone());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;

  stack.store().request_stop(&worker.id, &run_id, "manager stopped the run").await?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  settle_until(|| Ok(withheld_reason(&stack, &worker.id).unwrap().is_some())).await?;

  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the queued run is recorded");
  assert!(run.pid.is_none(), "a stopped run never launches");
  assert_eq!(stack.store().run_display_state(&worker.id, &run_id)?, RunDisplayState::Stopped);
  assert!(!stack.adapter.held_runs().contains(&key), "the stopped run leaves the hold");
  process_guard.track_all()?;
  Ok(())
}

/// Register a queued run of `kind` on `worker_id` with the fields its launch reads. A review run reviews a terminal work
/// run, as the review test above leaves it. Returns the queued run's id.
async fn register_queued_run_of_kind(
  stack: &Stack,
  worker_id: &str,
  kind: RunKind,
) -> anyhow::Result<String> {
  let review_of_run_id = if kind == RunKind::Review {
    register_run(stack, work_run(worker_id, "run-work", None), "do the work").await?;
    stack.record_terminal(worker_id, "run-work", RunOutcomeKind::Success).await?;
    Some("run-work".to_string())
  } else {
    None
  };
  let run_id = "run-queued";
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    review_of_run_id,
    ..synthetic_run(worker_id, run_id, kind)
  };
  register_run(stack, record, "do the work").await?;
  Ok(run_id.to_string())
}

/// The disk stays low across a server restart. The new process holds the run again at its boot dispatch, and the
/// held-run pass starts it once the space returns.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_held_run_stays_held_across_a_restart_while_low() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;
  let key = (worker.id.clone(), run_id.clone());

  let home = Arc::clone(&stack.home);
  drop(process_guard);
  drop(stack);
  let stack = Stack::start_on_home_with_min_free_disk_gib(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.boot().await?;
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the held run is recorded");
  assert!(run.pid.is_none(), "still held after the restart while the disk is low");
  assert_eq!(stack.store().run_display_state(&worker.id, &run_id)?, RunDisplayState::Queued);
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, &run_id), 0);

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    1,
    "the run starts once across the restart"
  );
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// The space returns before the server restarts. The boot dispatch starts the held run once, and a pass after the boot
/// starts nothing more.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_held_run_starts_once_when_space_returns_before_a_restart()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  stack.set_min_free_disk_gib(0)?;
  let home = Arc::clone(&stack.home);
  drop(process_guard);
  drop(stack);
  let stack = Stack::start_on_home(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.boot().await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    1,
    "the run starts once across the restart"
  );
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// Ten held runs and six GiB above a ten GiB floor, enough for twelve starts at 0.5 GiB each: one pass starts as many
/// held runs as the reserves allow, which is all ten.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_pass_starts_every_held_run_when_space_covers_them() -> anyhow::Result<()> {
  let mut script_entries =
    (0..10).map(|index| result_script(&format!("work {index}"))).collect::<Vec<_>>();
  script_entries.extend((0..10).map(|_| result_script("report consumed")));
  let scripts = Scripts::new(script_entries);
  let test_binary = std::env::current_exe()?;
  let target_dir = test_binary.parent().context("the test binary has a target directory")?;
  let home =
    Arc::new(tempfile::Builder::new().prefix("worker-run-disk-home-").tempdir_in(target_dir)?);
  let stack = Stack::start_on_home_with_min_free_disk_gib(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let held = hold_worker_runs(&stack, &manager.id, 10).await?;

  let free = free_gib(&stack)?;
  let floor = free.floor() as i64 - 6;
  anyhow::ensure!(floor >= 10, "the test disk needs at least 16 GiB free, has {free:.1}");
  stack.set_min_free_disk_gib(floor)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  settle_held_queue(&stack, &held).await?;
  let headroom = free - floor as f64;
  let allowed = ((headroom / START_RESERVE_GIB).floor() as usize).min(held.len());
  let started = started_by_pass(&stack, &held).iter().filter(|left| **left).count();
  anyhow::ensure!(
    started == allowed && started > 1,
    "one pass starts {allowed} held runs with {headroom:.2} GiB above the floor, started {started}"
  );
  for (worker_id, run_id) in &held {
    assert_eq!(stack.wait_terminal(worker_id, run_id).await?, RunOutcomeKind::Success);
    assert_eq!(builds_of_run(&stack, &scripts, worker_id, run_id), 1, "{run_id} starts once");
  }
  process_guard.track_all()?;
  Ok(())
}

/// Forty held runs and room for one to two GiB above the floor, enough for two or three starts at 0.5 GiB each: one
/// pass starts the oldest by `held_since` and leaves the newer runs held.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_pass_starts_held_runs_oldest_first_and_leaves_the_newest_held()
-> anyhow::Result<()> {
  const HELD: usize = 40;
  let gate_dir = tempfile::tempdir()?;
  let gate = gate_dir.path().join("release");
  // Each started run waits at the gate, so none finishes and starts a later pass while this pass is counted.
  let mut script_entries = (0..HELD)
    .map(|index| {
      let gated = format!("while [ ! -e '{}' ]; do sleep 0.05; done; ", gate.display());
      format!("{gated}{}", result_script(&format!("work {index}")))
    })
    .collect::<Vec<_>>();
  script_entries.extend((0..HELD).map(|_| result_script("report consumed")));
  let scripts = Scripts::new(script_entries);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let held = hold_worker_runs(&stack, &manager.id, HELD).await?;
  let mut hold_times = Vec::new();
  for (worker_id, run_id) in &held {
    hold_times.push(held_since(&stack, worker_id, run_id)?);
  }
  anyhow::ensure!(
    hold_times.windows(2).all(|pair| pair[0] < pair[1]),
    "the holds are stamped in creation order, so the held_since order is the hold order"
  );

  let free = free_gib(&stack)?;
  let floor = free.floor() as i64 - 1;
  anyhow::ensure!(floor >= 10, "the test disk needs at least 11 GiB free, has {free:.1}");
  stack.set_min_free_disk_gib(floor)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  // Each run the pass starts is admitted again by its own launch, after the pass. Those admissions settle before the
  // starts are counted.
  settle_held_queue(&stack, &held).await?;

  // A run leaves the held queue when the pass starts it. The pass holds back every standard run behind the first one
  // the headroom refuses, so the runs that left are the oldest ones.
  let left = started_by_pass(&stack, &held);
  let started = left.iter().filter(|left| **left).count();
  assert!(
    left.iter().take(started).all(|left| *left),
    "a newer held run left the queue while an older one stayed held: {left:?}"
  );
  let headroom = free - floor as f64;
  anyhow::ensure!(
    started as f64 * START_RESERVE_GIB <= headroom,
    "{started} starts reserve more than the {headroom:.2} GiB above the floor, admissions included"
  );
  assert!(
    (2..HELD).contains(&started),
    "one pass starts more than one and not all held runs, started {started}"
  );

  // Each started run has passed its launch's disk check before the floor goes back: a launch that is still dispatching
  // when the floor rises is refused and held again. No later pass may start the newer runs, so the floor goes back
  // before the started runs finish.
  for ((worker_id, run_id), departed) in held.iter().zip(&left) {
    if *departed {
      settle_until(|| Ok(builds_of_run(&stack, &scripts, worker_id, run_id) == 1)).await?;
    }
  }
  stack.set_min_free_disk_gib(LOW_FLOOR_GIB)?;
  std::fs::write(&gate, "")?;
  for ((worker_id, run_id), departed) in held.iter().zip(&left) {
    if *departed {
      assert_eq!(stack.wait_terminal(worker_id, run_id).await?, RunOutcomeKind::Success);
      assert_eq!(builds_of_run(&stack, &scripts, worker_id, run_id), 1, "{run_id} starts once");
    }
  }
  process_guard.track_all()?;
  Ok(())
}

/// A new launch runs the held pass for the older held runs, which start without waiting for the timer.
#[tokio::test]
#[ignore = "integration"]
async fn a_new_launch_starts_after_older_held_runs_without_waiting_for_timer() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![
    result_script("work done"),
    result_script("work done"),
    result_script("work done"),
    result_script("report consumed"),
    result_script("report consumed again"),
  ]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let older = stack
    .node("older", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let older_run_id = hold_worker_run(&stack, &older.id).await?;
  let newer = stack
    .node("newer", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;

  stack.set_min_free_disk_gib(1)?;
  stack
    .dispatch
    .admit_input(&newer.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let newer_run_id = launched_run_id(&stack.dispatch.dispatch_pending(&newer.id).await?)?;
  // The new launch runs the held pass in its own admission, so the older run starts without the timer's pass. The
  // order of the two runs' recorded starts is not asserted: each launch task records its start after its own
  // preparation, so the records can interleave by milliseconds.
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
  while stack
    .store()
    .read_run_sync(&older.id, &older_run_id)?
    .expect("the older held run is recorded")
    .started_at
    .is_none()
  {
    anyhow::ensure!(
      std::time::Instant::now() < deadline,
      "the older held run waited for the timer"
    );
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
  }
  assert_eq!(stack.wait_terminal(&newer.id, &newer_run_id).await?, RunOutcomeKind::Success);
  assert_eq!(stack.wait_terminal(&older.id, &older_run_id).await?, RunOutcomeKind::Success);
  assert_eq!(
    builds_of_run(&stack, &scripts, &older.id, &older_run_id),
    1,
    "the held run starts once"
  );
  assert_eq!(
    builds_of_run(&stack, &scripts, &newer.id, &newer_run_id),
    1,
    "the new run starts once"
  );

  let after_queue_empty = stack
    .node(
      "after-queue-empty",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("do the work", None)),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&after_queue_empty.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let empty_queue_run =
    launched_run_id(&stack.dispatch.dispatch_pending(&after_queue_empty.id).await?)?;
  assert_eq!(
    stack.wait_terminal(&after_queue_empty.id, &empty_queue_run).await?,
    RunOutcomeKind::Success
  );
  assert!(
    stack
      .store()
      .read_run_sync(&after_queue_empty.id, &empty_queue_run)?
      .expect("the new run is recorded")
      .started_at
      .is_some(),
    "a new run starts immediately when the held queue is empty"
  );
  assert_eq!(builds_of_run(&stack, &scripts, &after_queue_empty.id, &empty_queue_run), 1);
  process_guard.track_all()?;
  Ok(())
}

/// A held run that waits thirty minutes gets one wait report naming the free space and the floor. The run shows as
/// queued before and after the report, and a restart in between sends nothing new. A run that starts after the report
/// sends no second report.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_held_run_reports_once_after_thirty_minutes_across_a_restart()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    result_script("work done"),
    result_script("report consumed"),
    result_script("report consumed again"),
    result_script("report consumed once more"),
    result_script("report consumed last"),
  ]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;
  let key = (worker.id.clone(), run_id.clone());
  let claimed = held_since(&stack, &worker.id, &run_id)?;

  stack.adapter.start_held_runs(minutes_after(claimed, 29)).await?;
  assert!(waiting_reports(&stack, &manager.id)?.is_empty(), "no report before thirty minutes");
  assert_eq!(stack.store().run_display_state(&worker.id, &run_id)?, RunDisplayState::Queued);

  let home = Arc::clone(&stack.home);
  drop(process_guard);
  drop(stack);
  let stack = Stack::start_on_home_with_min_free_disk_gib(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.boot().await?;
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;

  stack.adapter.start_held_runs(minutes_after(claimed, 31)).await?;
  let reports = waiting_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.starts_with("run has waited 30 minutes in the held queue: low disk: ")
      && summary
        .ends_with("a start needs 1000000000.5 GiB; 0 held runs ahead; checked every 5 minutes"),
    "{summary}"
  );
  assert!(
    withheld_reason(&stack, &worker.id)?.is_none(),
    "the wait report writes no withheld fact"
  );
  assert_eq!(stack.store().run_display_state(&worker.id, &run_id)?, RunDisplayState::Queued);

  let home = Arc::clone(&stack.home);
  drop(process_guard);
  drop(stack);
  let stack = Stack::start_on_home_with_min_free_disk_gib(
    home,
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.boot().await?;
  // The boot only schedules the run's launch, and that launch puts the run back in the held queue. A pass that ends
  // before then starts nothing, and no later pass of this test would start the run.
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;
  stack.adapter.start_held_runs(minutes_after(claimed, 60)).await?;
  assert_eq!(
    waiting_reports(&stack, &manager.id)?.len(),
    1,
    "a restart after the report sends nothing new"
  );

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(minutes_after(claimed, 90)).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  stack.adapter.start_held_runs(minutes_after(claimed, 120)).await?;
  process_guard.track_all()?;
  assert_eq!(waiting_reports(&stack, &manager.id)?.len(), 1, "one wait report, never repeated");
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    1,
    "the run starts once after its report"
  );
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// A read of the held queue names each held run's cause, the held runs ahead of it in pass order and the pass interval. A
/// wait report after thirty minutes carries the same text for each run. Once the pass starts the runs, the read lists
/// none of them, and a run that never held is not listed either.
#[tokio::test]
#[ignore = "integration"]
async fn held_run_reads_name_the_cause_and_the_runs_ahead_in_pass_order() -> anyhow::Result<()> {
  const HELD: usize = 3;
  let mut entries =
    (0..HELD).map(|index| result_script(&format!("work {index}"))).collect::<Vec<_>>();
  entries.push(result_script("work fresh"));
  entries.extend((0..8).map(|_| result_script("report consumed")));
  let scripts = Scripts::new(entries);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let held = hold_worker_runs(&stack, &manager.id, HELD).await?;

  let reasons = stack.adapter.held_run_reasons()?;
  let read: Vec<(String, String)> =
    reasons.iter().map(|reason| (reason.session_id.clone(), reason.run_id.clone())).collect();
  assert_eq!(read, held, "the read lists the held runs in the order the pass starts them");
  let needed = LOW_FLOOR_GIB as f64 + START_RESERVE_GIB;
  for (ahead, reason) in reasons.iter().enumerate() {
    let ahead_text =
      if ahead == 1 { "1 held run ahead".to_string() } else { format!("{ahead} held runs ahead") };
    assert!(reason.held_reason.starts_with("low disk: "), "{}", reason.held_reason);
    assert!(reason.held_reason.contains(" GiB free on "), "{}", reason.held_reason);
    assert!(
      reason.held_reason.ends_with(&format!(
        ", a start needs {needed:.1} GiB; {ahead_text}; checked every 5 minutes"
      )),
      "{}",
      reason.held_reason
    );
  }

  let claimed = held_since(&stack, &held[0].0, &held[0].1)?;
  stack.adapter.start_held_runs(minutes_after(claimed, 31)).await?;
  let summaries = waiting_reports(&stack, &manager.id)?
    .iter()
    .map(|report| report["summary"].as_str().unwrap_or_default().to_string())
    .collect::<Vec<_>>();
  assert_eq!(summaries.len(), HELD, "each held run gets one wait report: {summaries:?}");
  for reason in &reasons {
    assert!(
      summaries.iter().any(|summary| summary.ends_with(&reason.held_reason)),
      "no wait report names {}: {summaries:?}",
      reason.held_reason
    );
  }

  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  settle_held_queue(&stack, &held).await?;
  for (worker_id, run_id) in &held {
    assert_eq!(stack.wait_terminal(worker_id, run_id).await?, RunOutcomeKind::Success);
  }
  assert!(
    stack.adapter.held_run_reasons()?.is_empty(),
    "a run the pass started carries no held reason"
  );

  let fresh = stack
    .node("fresh", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  stack
    .dispatch
    .admit_input(&fresh.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let fresh_run = launched_run_id(&stack.dispatch.dispatch_pending(&fresh.id).await?)?;
  assert_eq!(stack.wait_terminal(&fresh.id, &fresh_run).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  assert!(
    stack.adapter.held_run_reasons()?.is_empty(),
    "a run that never held carries no held reason"
  );
  Ok(())
}

/// A cancel while the run waits stores a durable stop request. Neither the held-run pass nor a dispatch starts the run
/// once the headroom returns.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_cancelled_held_run_does_not_start() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  stack.store().request_stop(&worker.id, &run_id, &format!("chat-cancel:{run_id}")).await?;
  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  let decision = stack.dispatch.dispatch_pending(&worker.id).await?;
  assert_eq!(decision["launch"], json!(false), "{decision}");
  process_guard.track_all()?;
  let run =
    stack.store().read_run_sync(&worker.id, &run_id)?.expect("the cancelled run is recorded");
  assert!(run.pid.is_none(), "the cancelled run never launches");
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, &run_id), 0);
  assert!(stack.adapter.held_runs().is_empty(), "the held set drops the cancelled run");
  Ok(())
}

/// A task that closes while its run waits does not start the run once the headroom returns.
#[tokio::test]
#[ignore = "integration"]
async fn disk_headroom_held_run_of_a_closed_task_does_not_start() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  stack.close(&worker.id, "close-while-held").await?;
  stack.set_min_free_disk_gib(0)?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the held run is recorded");
  assert!(run.pid.is_none(), "the run of a closed task never launches");
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, &run_id), 0);
  assert!(stack.adapter.held_runs().is_empty(), "the held set drops the run of a closed task");
  process_guard.track_all()?;
  Ok(())
}

/// A dispatch executor whose launch of one session hangs before it reaches the adapter, as a launch that never spawns
/// would. Every other session launches through the adapter. Once released, the stuck launch goes on through it.
struct StuckLaunch {
  inner: Arc<dyn charliebot_tasks::dispatch::DispatchExecutor>,
  stuck_session_id: String,
  entered: Arc<std::sync::atomic::AtomicBool>,
  release: Arc<tokio::sync::Notify>,
}

impl charliebot_tasks::dispatch::DispatchExecutor for StuckLaunch {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> futures_util::future::BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      if session_id == self.stuck_session_id {
        self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
        self.release.notified().await;
      }
      self.inner.launch(session_id, pending_inputs, launch_run_id).await
    })
  }
}

/// A launch that never spawns holds neither the held pass nor a new launch: while it hangs, the held runs of other
/// sessions start and a new launch starts, and once released the stuck run starts once.
#[tokio::test]
#[ignore = "integration"]
async fn a_launch_that_never_spawns_stalls_neither_the_held_pass_nor_a_new_launch()
-> anyhow::Result<()> {
  let scripts = Scripts::new(
    (0..4)
      .map(|index| result_script(&format!("work {index}")))
      .chain((0..4).map(|_| result_script("report consumed")))
      .collect(),
  );
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;

  // Space runs short: three runs are held, the stuck one first.
  let stuck = stack
    .node("stuck", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let stuck_run_id = hold_worker_run(&stack, &stuck.id).await?;
  let older = stack
    .node("older", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let older_run_id = hold_worker_run(&stack, &older.id).await?;
  let other = stack
    .node("other", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let other_run_id = hold_worker_run(&stack, &other.id).await?;

  // From here on the stuck session's launch hangs before the adapter.
  let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let release = Arc::new(tokio::sync::Notify::new());
  let inner: Arc<dyn charliebot_tasks::dispatch::DispatchExecutor> = stack.adapter.clone();
  stack.dispatch.set_executor(Some(Arc::new(StuckLaunch {
    inner,
    stuck_session_id: stuck.id.clone(),
    entered: Arc::clone(&entered),
    release: Arc::clone(&release),
  })));

  // Space returns. The held pass moves past the stuck launch after its bound, while the launch still hangs, and the
  // other held runs start.
  stack.set_min_free_disk_gib(1)?;
  stack.adapter.set_held_dispatch_wait(Duration::from_millis(20));
  tokio::time::timeout(TEST_DEADLINE, stack.adapter.start_held_runs(UtcDateTime::now()))
    .await
    .map_err(|_| anyhow::anyhow!("the held pass waited on the launch that never spawns"))??;
  tokio::time::timeout(TEST_DEADLINE, async {
    while !entered.load(std::sync::atomic::Ordering::SeqCst) {
      tokio::task::yield_now().await;
    }
  })
  .await
  .map_err(|_| anyhow::anyhow!("the stuck launch was never reached"))?;
  assert_eq!(stack.wait_terminal(&older.id, &older_run_id).await?, RunOutcomeKind::Success);
  assert_eq!(stack.wait_terminal(&other.id, &other_run_id).await?, RunOutcomeKind::Success);

  // A new launch starts while the stuck launch still hangs.
  let newer = stack
    .node("newer", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  stack
    .dispatch
    .admit_input(&newer.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let newer_run_id = launched_run_id(&stack.dispatch.dispatch_pending(&newer.id).await?)?;
  assert_eq!(stack.wait_terminal(&newer.id, &newer_run_id).await?, RunOutcomeKind::Success);

  // Released, the stuck launch goes on, and its run starts once.
  release.notify_one();
  assert_eq!(stack.wait_terminal(&stuck.id, &stuck_run_id).await?, RunOutcomeKind::Success);
  for (session_id, run_id) in [
    (&stuck.id, &stuck_run_id),
    (&older.id, &older_run_id),
    (&other.id, &other_run_id),
    (&newer.id, &newer_run_id),
  ] {
    assert_eq!(builds_of_run(&stack, &scripts, session_id, run_id), 1, "{run_id} starts once");
  }
  process_guard.track_all()?;
  Ok(())
}

/// A held run that its own session's live run declines holds back no launch in another session. The new launch in the
/// other session starts at once, and the held run waits for the live run to end.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_run_declined_for_its_busy_session_holds_back_no_other_session() -> anyhow::Result<()>
{
  let gate_dir = tempfile::tempdir()?;
  let gate = gate_dir.path().join("release");
  let gated = format!("while [ ! -e '{}' ]; do sleep 0.05; done; ", gate.display());
  let scripts = Scripts::new(vec![
    format!("{gated}{}", result_script("live work")),
    result_script("work done"),
    result_script("work done again"),
    result_script("report consumed"),
    result_script("report consumed again"),
    result_script("report consumed once more"),
  ]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    1,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let busy = stack
    .node("busy", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  // The live run keeps its process until the gate opens, so the session stays busy for the whole test.
  let live = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&busy.id, "run-live", RunKind::Work)
  };
  register_run(&stack, live, "do the work").await?;
  stack.adapter.launch(&busy.id, "run-live")?;
  settle_until(|| {
    Ok(stack.store().read_run_sync(&busy.id, "run-live")?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;

  // The held run waits in the same session, behind the live run.
  stack.set_min_free_disk_gib(LOW_FLOOR_GIB)?;
  let held = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&busy.id, "run-held", RunKind::Work)
  };
  register_run(&stack, held, "do the work").await?;
  stack.adapter.launch(&busy.id, "run-held")?;
  let held_key = (busy.id.clone(), "run-held".to_string());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&held_key))).await?;

  // A new launch in another session passes the held run: the held run's dispatch declines for its busy session.
  stack.set_min_free_disk_gib(1)?;
  let other = stack
    .node("other", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  stack
    .dispatch
    .admit_input(&other.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let other_run_id = launched_run_id(&stack.dispatch.dispatch_pending(&other.id).await?)?;
  assert!(
    stack.adapter.held_runs().contains(&held_key),
    "the held run still waits for its busy session"
  );
  // The launch task decides its admission after the dispatch returns: wait until the run is held or has its process.
  let other_key = (other.id.clone(), other_run_id.clone());
  settle_until(|| {
    let spawned =
      stack.store().read_run_sync(&other.id, &other_run_id)?.is_some_and(|run| run.pid.is_some());
    Ok(spawned || stack.adapter.held_runs().contains(&other_key))
  })
  .await?;
  assert!(
    !stack.adapter.held_runs().contains(&other_key),
    "the new launch in another session starts at once"
  );

  std::fs::write(&gate, "")?;
  assert_eq!(stack.wait_terminal(&other.id, &other_run_id).await?, RunOutcomeKind::Success);
  assert_eq!(stack.wait_terminal(&busy.id, "run-live").await?, RunOutcomeKind::Success);
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  assert_eq!(stack.wait_terminal(&busy.id, "run-held").await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  Ok(())
}

/// A pid above the kernel's pid_max, so no process has it.
const UNUSED_PID: u32 = (1 << 22) + 95;

/// A dispatch executor whose first launch in `live`'s session registers `live` with a process and then declines, as a
/// dispatch does when a process starts in its session while the dispatch runs. Every other launch goes through `inner`.
struct ProcessStartsMidDispatch {
  inner: Arc<dyn charliebot_tasks::dispatch::DispatchExecutor>,
  store: Arc<charliebot_store::Store>,
  live: RunRecord,
  fired: std::sync::atomic::AtomicBool,
}

impl charliebot_tasks::dispatch::DispatchExecutor for ProcessStartsMidDispatch {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> futures_util::future::BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      if session_id != self.live.session_id.as_str()
        || self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
      {
        return self.inner.launch(session_id, pending_inputs, launch_run_id).await;
      }
      let guard = self.store.control_lock().await;
      self
        .store
        .register_run_locked(&guard, session_id, self.live.clone(), Some("do the work"))
        .await?;
      drop(guard);
      self.store.record_launch(session_id, &self.live.id, UNUSED_PID, "unused-pid-start").await?;
      Ok(None)
    })
  }
}

/// A held run whose session starts a process while the held pass dispatches the run holds back no launch of another
/// session. The pass reads the session's processes before the dispatch and finds none; the dispatch then declines for
/// the process that started meanwhile. The pass reads the session again after the decline, so the new launch in the
/// other session starts at once, and the held run keeps waiting for that process.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_run_declined_for_a_process_its_session_starts_mid_dispatch_holds_back_no_other_session()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack = Stack::start_with_min_free_disk_gib(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    LOW_FLOOR_GIB,
  )
  .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let busy = stack
    .node("busy", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let held_key = (busy.id.clone(), hold_worker_run(&stack, &busy.id).await?);
  let other = stack
    .node("other", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;

  // Space returns. From here on, the held run's dispatch finds a process started in its session.
  let inner: Arc<dyn charliebot_tasks::dispatch::DispatchExecutor> = stack.adapter.clone();
  stack.dispatch.set_executor(Some(Arc::new(ProcessStartsMidDispatch {
    inner,
    store: Arc::clone(&stack.features.store),
    live: synthetic_run(&busy.id, "run-live", RunKind::Work),
    fired: std::sync::atomic::AtomicBool::new(false),
  })));
  let floor = free_gib(&stack)?.floor() as i64 - 1;
  stack.set_min_free_disk_gib(floor)?;
  stack
    .dispatch
    .admit_input(&other.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let other_run_id = launched_run_id(&stack.dispatch.dispatch_pending(&other.id).await?)?;
  let other_key = (other.id.clone(), other_run_id.clone());
  // The new launch's admission runs the held pass, which dispatches the held run into the busy session.
  settle_until(|| {
    let spawned =
      stack.store().read_run_sync(&other.id, &other_run_id)?.is_some_and(|run| run.pid.is_some());
    Ok(spawned || stack.adapter.held_runs().contains(&other_key))
  })
  .await?;
  assert!(
    !stack.adapter.held_runs().contains(&other_key),
    "the new launch in another session starts at once"
  );
  assert!(
    stack.adapter.held_runs().contains(&held_key),
    "the held run waits for the process its session started"
  );
  assert_eq!(stack.wait_terminal(&other.id, &other_run_id).await?, RunOutcomeKind::Success);
  process_guard.track_all()?;
  Ok(())
}

/// Hold a queued worker run: admit its start input, dispatch it, and wait until the launch records the run as held.
async fn hold_worker_run(stack: &Stack, worker_id: &str) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(worker_id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let run_id = launched_run_id(&stack.dispatch.dispatch_pending(worker_id).await?)?;
  let key = (worker_id.to_string(), run_id.clone());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;
  Ok(run_id)
}

/// Hold a queued run on each of `count` new workers under `manager_id`, in creation order. Returns each worker's id
/// with its held run's id.
async fn hold_worker_runs(
  stack: &Stack,
  manager_id: &str,
  count: usize,
) -> anyhow::Result<Vec<(String, String)>> {
  let mut held = Vec::new();
  for index in 0..count {
    let name = format!("w{index}");
    let worker = stack
      .node(&name, Some(manager_id), TaskProfile::Worker, Some(spec("do the work", None)))
      .await?;
    let run_id = hold_worker_run(stack, &worker.id).await?;
    held.push((worker.id, run_id));
  }
  Ok(held)
}

/// Whether the held pass has taken each run out of the held queue, in the order of `held`.
fn started_by_pass(stack: &Stack, held: &[(String, String)]) -> Vec<bool> {
  let still_held = stack.adapter.held_runs();
  held
    .iter()
    .map(|(worker_id, run_id)| !still_held.contains(&(worker_id.clone(), run_id.clone())))
    .collect()
}

/// Wait until the held queue has kept its state for one quiet second. A pass's starts are admitted again by their own
/// launches after the pass returns, so the queue is counted only once those admissions have settled.
async fn settle_held_queue(stack: &Stack, held: &[(String, String)]) -> anyhow::Result<()> {
  const QUIET: Duration = Duration::from_secs(1);
  let deadline = std::time::Instant::now() + TEST_DEADLINE;
  let mut state = started_by_pass(stack, held);
  let mut quiet_since = std::time::Instant::now();
  loop {
    tokio::time::sleep(Duration::from_millis(20)).await;
    let now_state = started_by_pass(stack, held);
    if now_state != state {
      state = now_state;
      quiet_since = std::time::Instant::now();
    } else if quiet_since.elapsed() >= QUIET {
      return Ok(());
    }
    anyhow::ensure!(
      std::time::Instant::now() < deadline,
      "the held queue kept changing before the test deadline"
    );
  }
}

/// The backend builds of one run, counted by its run directory.
fn builds_of_run(stack: &Stack, scripts: &Scripts, session_id: &str, run_id: &str) -> usize {
  let run_dir = stack.store().run_dir(session_id, run_id);
  scripts
    .builds()
    .iter()
    .filter(|build| build.launch.log_dir.as_deref() == Some(run_dir.as_path()))
    .count()
}

/// The reason of the session's `run_launch_withheld` fact, when one landed.
fn withheld_reason(stack: &Stack, session_id: &str) -> anyhow::Result<Option<String>> {
  Ok(
    stack
      .run_events(session_id)?
      .into_iter()
      .find(|event| event["type"] == event_types::RUN_LAUNCH_WITHHELD)
      .map(|event| event["reason"].as_str().unwrap_or_default().to_string()),
  )
}

/// The served checkout's `prompts` directory, replaced by a directory of links to each file of the repository's
/// `prompts`, so a test can remove one document's link without touching the repository.
fn served_prompts_dir(stack: &Stack) -> anyhow::Result<PathBuf> {
  let served = stack.cfg.charliebot_home.join("checkout").join("prompts");
  std::fs::remove_file(&served)?;
  std::fs::create_dir(&served)?;
  for entry in std::fs::read_dir(repo_checkout()?.join("prompts"))? {
    let entry = entry?;
    std::os::unix::fs::symlink(entry.path(), served.join(entry.file_name()))?;
  }
  Ok(served)
}

/// A work run whose launch snapshot cannot read `task_base.md` stays queued with no process, fact or report. Once the
/// document reads again, the held-run pass starts it, and its input is written by that one launch.
#[tokio::test]
#[ignore = "integration"]
async fn an_unreadable_prompt_document_holds_a_work_run_until_it_reads_again() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![result_script("work done"), result_script("report consumed")]);
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let served = served_prompts_dir(&stack)?;
  std::fs::remove_file(served.join("task_base.md"))?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  assert_eq!(
    stack.adapter.prompt_launch_refusals(&worker.id, &run_id),
    1,
    "the first launch was refused"
  );
  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the queued run is recorded");
  assert!(run.pid.is_none(), "no process, stays queued");
  assert!(withheld_reason(&stack, &worker.id)?.is_none(), "no withheld fact while held");
  assert!(stack.child_reports(&manager.id)?.is_empty(), "no report while held");
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    0,
    "the worker never reached its backend"
  );
  let run_dir = stack.store().run_dir(&worker.id, &run_id);
  assert!(!run_dir.join(LAUNCH_TEXT_FILENAME).exists(), "no input is written by a refused launch");

  std::os::unix::fs::symlink(
    repo_checkout()?.join("prompts").join("task_base.md"),
    served.join("task_base.md"),
  )?;
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);
  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  process_guard.track_all()?;
  assert_eq!(builds_of_run(&stack, &scripts, &worker.id, &run_id), 1, "the held run starts once");
  assert!(run_dir.join(LAUNCH_TEXT_FILENAME).exists(), "the launch wrote its input");
  settle_node(&stack, &manager.id).await?;
  process_guard.track_all()?;
  Ok(())
}

/// A work run whose `task_base.md` stays unreadable is launched until the attempt bound, then ends as blocked. Its
/// parent gets the one report that names the document and the error, no process starts, and the run leaves the queue.
#[tokio::test]
#[ignore = "integration"]
async fn an_unreadable_prompt_document_ends_a_work_run_as_blocked_after_its_attempts()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let served = served_prompts_dir(&stack)?;
  std::fs::remove_file(served.join("task_base.md"))?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;
  assert_blocked_after_attempts(
    &stack,
    &scripts,
    &manager.id,
    &worker.id,
    &run_id,
    "prompts/task_base.md",
  )
  .await?;
  process_guard.track_all()?;
  Ok(())
}

/// A work run whose launch snapshot reads its rules but whose `session_info` section cannot render is refused at the
/// worker's start, after the snapshot. Each such refusal counts toward the attempt bound, so the run ends as blocked
/// like one whose snapshot is refused.
#[tokio::test]
#[ignore = "integration"]
async fn a_work_run_whose_session_info_cannot_render_ends_as_blocked_after_its_attempts()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  let process_guard = StackProcessGuard::new(&stack);
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  let served = served_prompts_dir(&stack)?;
  // The served worker.md without its `session_info` marker: the snapshot reads other sections of it, so it passes.
  let worker_md = std::fs::read_to_string(repo_checkout()?.join("prompts").join("worker.md"))?;
  let marker = "<!-- section: session_info -->";
  assert!(worker_md.contains(marker), "the repository's worker.md carries the session_info marker");
  std::fs::remove_file(served.join("worker.md"))?;
  std::fs::write(served.join("worker.md"), worker_md.replacen(marker, "", 1))?;
  let run_id = hold_worker_run(&stack, &worker.id).await?;

  assert_eq!(
    stack.adapter.prompt_launch_refusals(&worker.id, &run_id),
    1,
    "the first launch was refused"
  );
  assert_eq!(
    builds_of_run(&stack, &scripts, &worker.id, &run_id),
    0,
    "the worker never reached its backend"
  );
  assert_blocked_after_attempts(
    &stack,
    &scripts,
    &manager.id,
    &worker.id,
    &run_id,
    "prompts/worker.md",
  )
  .await?;
  process_guard.track_all()?;
  Ok(())
}

/// Each held-run pass launches the held run again, until the attempt bound. The launch that reaches the bound ends the
/// run as blocked: its parent gets the one report, which names `document`, no process starts, and the run leaves the
/// queue. The run must be held with one refusal already counted.
async fn assert_blocked_after_attempts(
  stack: &Stack,
  scripts: &Scripts,
  manager_id: &str,
  worker_id: &str,
  run_id: &str,
  document: &str,
) -> anyhow::Result<()> {
  let key = (worker_id.to_string(), run_id.to_string());
  // The attempt bound is 5 launches (`PROMPT_LAUNCH_ATTEMPTS`, private to the `execution` module). The first launch is
  // `hold_worker_run`; each held-run pass makes one more. The refusal that reaches the bound ends the run and drops its
  // count, so only the refusals below the bound are visible. Each refusal that holds the run again shows its count and
  // the held set together.
  for attempt in 2..=5 {
    stack.adapter.start_held_runs(UtcDateTime::now()).await?;
    if attempt < 5 {
      settle_until(|| {
        Ok(
          stack.adapter.held_runs().contains(&key)
            && stack.adapter.prompt_launch_refusals(worker_id, run_id) == attempt,
        )
      })
      .await?;
    }
  }
  settle_until(|| Ok(!stack.child_reports(manager_id)?.is_empty())).await?;
  let reports = stack.child_reports(manager_id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "blocked", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(summary.contains(document), "{reports:?}");
  assert!(summary.contains("after 5 launch attempts"), "{reports:?}");
  assert!(withheld_reason(stack, worker_id)?.is_some(), "the run's withheld fact landed");
  assert_eq!(builds_of_run(stack, scripts, worker_id, run_id), 0, "no process started");

  stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  assert!(!stack.adapter.held_runs().contains(&key), "the blocked run left the queue");
  assert_eq!(
    stack.adapter.prompt_launch_refusals(worker_id, run_id),
    0,
    "its refusal count left with it"
  );
  Ok(())
}

/// A non-space failure in the end path lands the run at once and starts no retry. A success fact whose delivery hits
/// EIO sends no failed report.
#[tokio::test]
#[ignore = "integration"]
async fn non_space_end_failure_lands_immediately_and_starts_no_retry() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    result_script("work done"),
    result_script("more work done"),
    result_script("report consumed"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;

  // First half: the run_finished write raises EACCES, not space.
  let _first_fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::RUN_FINISHED,
    &[worker.id.as_str()],
    1,
    libc::EACCES,
  );
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let first = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(
    stack.wait_terminal(&worker.id, &first).await?,
    RunOutcomeKind::Failed,
    "landed immediately by the existing path"
  );
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  settle_node(&stack, &manager.id).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert_eq!(outcomes, vec![json!("failed")], "the failed landing reports once");
  assert!(stack.adapter.landing_retry_nodes().is_empty(), "no retry for a non-space error");

  // Second half: a success fact whose delivery hits EIO. The durable outcome governs, so no failed report follows.
  let _second_fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::CHILD_REPORT,
    &[manager.id.as_str()],
    50,
    libc::EIO,
  );
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "More work.", "user", json!({}))
    .await?;
  let second = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  let second_outcome = stack.wait_terminal(&worker.id, &second).await?;
  assert_eq!(second_outcome, RunOutcomeKind::Success);
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert!(!outcomes[1..].contains(&json!("failed")), "{outcomes:?}");
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// A `/bin/sh` script that prints each event as one JSON line and then runs `tail`.
fn script_lines(events: &[Value], tail: &str) -> String {
  let mut commands = vec![":".to_string()];
  for event in events {
    let line = serde_json::to_string(event).expect("a JSON value serializes");
    assert!(!line.contains('\''), "a scripted event line must not contain a single quote");
    commands.push(format!("printf '%s\\n' '{line}'"));
  }
  commands.push(tail.to_string());
  commands.join("; ")
}

/// The events of a run's events log, one per line.
fn run_log(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<Vec<Value>> {
  let path = stack.store().run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
  std::fs::read_to_string(path)?
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| Ok(serde_json::from_str(line)?))
    .collect()
}

/// Over a non-Claude backend: the launch carries no `claude_account` either.
#[tokio::test]
#[ignore = "integration"]
async fn unpooled_fresh_worker_launch_carries_no_account_on_a_non_claude_backend()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("done")]);
  let stack = scripted_stack(&scripts).await?;
  let worker = stack
    .node("w", None, TaskProfile::Worker, Some(spec("ship it", Some(TaskType::QuickEdit))))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  assert!(scripts.builds()[0].launch.backend_kwargs.get("claude_account").is_none());
  Ok(())
}

/// A launched worker run holds its busy interval from its recorded start while its process is alive, and the terminal
/// fact closes the interval. The sidebar paints that interval as the row's spinner.
#[tokio::test]
#[ignore = "integration"]
async fn a_launched_worker_run_holds_its_busy_interval_until_it_finishes() -> anyhow::Result<()> {
  let gate_dir = tempfile::tempdir()?;
  let gate = gate_dir.path().join("release");
  let script =
    format!("while [ ! -e '{}' ]; do sleep 0.05; done; {}", gate.display(), result_script("done"));
  let scripts = Scripts::new(vec![script]);
  let stack = scripted_stack(&scripts).await?;
  let worker = stack
    .node("w", None, TaskProfile::Worker, Some(spec("ship it", Some(TaskType::QuickEdit))))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;
  assert_eq!(stack.store().busy_since(&worker.id), None, "no interval opens before the launch");

  stack.adapter.launch(&worker.id, "run-work")?;
  // The process waits at the gate, so the run stays alive for every assertion until the gate opens.
  settle_until(|| Ok(stack.store().busy_since(&worker.id).is_some())).await?;
  let run =
    stack.store().read_run_sync(&worker.id, "run-work")?.expect("the launched run is registered");
  assert!(
    run.pid.is_some() && run.ended_at.is_none(),
    "the process is launched and the run has not ended"
  );
  assert_eq!(
    stack.store().busy_since(&worker.id),
    run.started_at,
    "the interval opens at the recorded start"
  );

  std::fs::write(&gate, "")?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  assert_eq!(stack.store().busy_since(&worker.id), None, "the finish closes the interval");
  Ok(())
}

// ---------------------------------------------------------------------------
// Quota failover over the backend pool
// ---------------------------------------------------------------------------

/// The review feedback an interrupted run answered, bound to its revision batch.
const REVIEW_FEEDBACK: &str = "Review: the rename missed the call in foo.py";

/// A stack with three options over one scripted type, `fake`, `fake2` and `fake3`, and the pool `fake2` then `fake3`.
async fn failover_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
  let options = ["fake", "fake2", "fake3"]
    .map(|id| BackendOption { model: "fake-model".to_string(), ..scripts.option(id, BACKEND_TYPE) })
    .to_vec();
  let stack = Stack::start_with(options, vec!["fake2".to_string(), "fake3".to_string()]).await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// Install a synthetic shell router in the stack's hot-reloaded configuration.
fn install_router(
  stack: &Stack,
  directory: &Path,
  body: &str,
  arguments: &[String],
) -> anyhow::Result<()> {
  install_router_on(stack, stack.cfg.as_ref().clone(), directory, body, arguments)
}

/// Install a synthetic shell router in `cfg`, and serve `cfg` as the stack's hot-reloaded configuration.
fn install_router_on(
  stack: &Stack,
  mut cfg: CharlieBotConfig,
  directory: &Path,
  body: &str,
  arguments: &[String],
) -> anyhow::Result<()> {
  let path = directory.join("fake-router.sh");
  std::fs::write(&path, format!("set -eu\n{body}\n"))?;
  let mut command = vec!["/bin/sh".to_string(), path.display().to_string()];
  command.extend(arguments.iter().cloned());
  cfg.backends.routing = Some(RoutingConfig { command });
  stack.replace_config(cfg)
}

/// A router body that prints `answer` as its one JSON object. It drains its request first, as a router reads its stdin.
fn router_answer_body(answer: Value) -> String {
  format!("cat >/dev/null\nprintf '%s' '{answer}'")
}

/// A router body that routes to `backends` in that order.
fn router_order_body(backends: &[&str]) -> String {
  router_answer_body(json!({"routed": true, "backends": backends, "reason": "design p=0.9"}))
}

/// A router body that fails: it writes `router boom` to stderr and exits 3.
const FAILING_ROUTER: &str = "cat >/dev/null\nprintf '%s' 'router boom' >&2\nexit 3";

/// A manager over the scripted options `fake` and `fake2` with the pool `pool`, holding a takeoff message. The
/// dispatcher has no executor, so the admitted message stays pending and launches nothing.
async fn delegating_manager(scripts: &Scripts, pool: &[&str]) -> anyhow::Result<(Stack, String)> {
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let stack = Stack::start_with(options, pool.iter().map(|id| id.to_string()).collect()).await?;
  stack.write_access_key()?;
  let manager = stack.node("router-parent", None, TaskProfile::Manager, None).await?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "Take off and delegate this.", "user", json!({}))
    .await?;
  Ok((stack, manager.id))
}

/// The body of a repo-less quick-edit delegation under `manager_id`.
fn quick_edit_body(manager_id: &str) -> Value {
  json!({"session_id": manager_id, "description": task_spec_markdown("run the quick edit"), "task_type": "quick-edit"})
}

/// A route that names the pool: the child keeps the pool id, and the node records the route with its pool flag.
#[tokio::test]
#[ignore = "integration"]
async fn a_route_naming_the_pool_keeps_the_pool_id_on_the_child() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pool work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), &router_order_body(&[ROTATION_POOL_ID]), &[])?;

  let (status, delegated) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&manager)).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(
    meta.backend, ROTATION_POOL_ID,
    "the child keeps the pool id and its first turn selects the member"
  );
  assert_eq!(
    meta.extra("route").and_then(|route| route.get("backends")),
    Some(&json!([ROTATION_POOL_ID]))
  );
  Ok(())
}

/// The `backends.options` entries of the scripted `options`, each with the token its builds read.
fn option_entries(options: &[BackendOption]) -> String {
  options
    .iter()
    .map(|option| {
      let token = option.type_fields.get(TOKEN_FIELD).and_then(|value| value.as_str()).expect("a scripted option has its token");
      format!(
        "    - id: {id}\n      label: {id}\n      type: {BACKEND_TYPE}\n      model: {model}\n      {TOKEN_FIELD}: {token}\n",
        id = option.id,
        model = option.model,
      )
    })
    .collect()
}

/// The `server` section the harness runs with (`Stack::config`), written out because a loaded config otherwise takes the
/// host defaults: a nonzero session memory cap starts a session cgroup, which a test host without the agents slice fails,
/// and the headroom and work-guard switches make a launch depend on the host too.
const HOME_SERVER_SECTION: &str = concat!(
  "server:\n",
  "  host: 127.0.0.1\n",
  "  port: 18650\n",
  "  subprocess_buffer_limit_mb: 1\n",
  "  session_memory_max_mb: 0\n",
  "  session_swap_max_mb: 0\n",
  "  session_tasks_max: 0\n",
  "  min_free_disk_gib: 0\n",
  "  enable_session_cpu_weight: true\n",
  "  enable_session_io_weight: true\n",
  "  enable_local_work_guard: false\n",
);

/// The config a home loads when its `backends` section is `backends` (YAML under the key, indented two spaces) over the
/// scripted `options`. It goes through the config loader, so a `backends.pools` entry declares its pool as a host home
/// does.
fn home_config(
  stack: &Stack,
  options: &[BackendOption],
  backends: &str,
) -> anyhow::Result<CharlieBotConfig> {
  let home = stack.home.path();
  let yaml = format!(
    "{HOME_SERVER_SECTION}paths:\n  workspace_dirs: []\n  worktree_dir: {}\n  scratch_dir: {}\nbackends:\n{backends}  options:\n{}",
    home.join("worktrees").display(),
    home.join("scripts").display(),
    option_entries(options),
  );
  std::fs::write(home.join("config.yaml"), yaml)?;
  Ok(stack.features.hooks.load_config(home)?)
}

/// Delegate `body` through the served configuration and wait for the work run it registers. The run must name one of
/// `members` as its backend, record that member's model, and end successfully: a run that cannot resolve its backend
/// fails here, at the launch the live delegation failed at.
async fn delegate_and_run(
  stack: &Stack,
  body: Value,
  members: &[&str],
) -> anyhow::Result<(String, RunRecord)> {
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let run_id = text(&delegated, "run_id")?;
  let outcome = stack.wait_terminal(&child_id, &run_id).await?;
  let error = error_text(stack, &child_id, &run_id)?;
  assert_eq!(outcome, RunOutcomeKind::Success, "the work run ended {outcome:?}: {error}");
  let run = stack
    .store()
    .read_run_sync(&child_id, &run_id)?
    .expect("the delegation registers its work run");
  let member = run.backend.clone().unwrap_or_default();
  assert!(
    members.contains(&member.as_str()),
    "the work run names backend {member:?}, want a member of {members:?}"
  );
  assert_eq!(
    run.model.as_deref(),
    Some(format!("{member}-model").as_str()),
    "the run records its member's model"
  );
  Ok((child_id, run))
}

/// The child keeps the pool id, and its `pool_member` names one of the pool's `members`.
async fn assert_child_keeps_pool_and_member(
  stack: &Stack,
  child_id: &str,
  pool: &str,
  members: &[&str],
) -> anyhow::Result<()> {
  let meta = stack.store().load_task_meta(child_id).await?;
  assert_eq!(meta.backend, pool, "the child keeps the pool id");
  let member =
    meta.extra(model_pool::POOL_MEMBER_FIELD).and_then(Value::as_str).unwrap_or_default();
  assert!(
    members.contains(&member),
    "the child records pool_member {member:?}, want a member of {members:?}"
  );
  Ok(())
}

/// The `backends` of a home that names the rotate pool `light` over `fake` and `fake2`, with its `calls`.
const LIGHT_POOL_BACKENDS: &str = "  pools:\n    - {id: light, label: Light, rule: rotate, members: [fake, fake2]}\n  calls:\n    worker: light\n    review: light\n    verify: light\n";

/// The `backends` of a home whose rotate pool `auto` holds `fake`, `fake2` and `fake3`, with `calls.verify` naming it.
/// On a rotate pool the position order makes a member exclusion visible: the first selection starts at `fake`.
const AUTO_VERIFY_BACKENDS: &str = "  pools:\n    - {id: auto, label: Auto, rule: rotate, members: [fake, fake2, fake3]}\n  calls:\n    verify: auto\n";

/// The `backends` of a home with a work pool (`fake`, `fake2`) and a disjoint review pool (`fake3`, `fake4`), and
/// `calls.review` naming the review pool.
const SPLIT_POOL_BACKENDS: &str = "  pools:\n    - {id: workpool, label: Work, rule: rotate, members: [fake, fake2]}\n    - {id: reviewpool, label: Review, rule: rotate, members: [fake3, fake4]}\n  calls:\n    review: reviewpool\n";

/// The `backends` of a home whose review pool holds `fake`, the first work-pool member, beside `fake3`.
const OVERLAPPING_POOL_BACKENDS: &str = "  pools:\n    - {id: workpool, label: Work, rule: rotate, members: [fake, fake2]}\n    - {id: reviewpool, label: Review, rule: rotate, members: [fake, fake3]}\n  calls:\n    review: reviewpool\n";

/// The `backends` of a home with one work pool and no `calls.review` key.
const ROUTE_ONLY_BACKENDS: &str =
  "  pools:\n    - {id: workpool, label: Work, rule: rotate, members: [fake, fake2]}\n";

/// A router whose `run_on: light` answers the pool `light`: the routine delegation's work run launches on one member
/// of `light`.
#[tokio::test]
#[ignore = "integration"]
async fn a_routine_delegation_launches_on_a_light_member() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("light work done")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, LIGHT_POOL_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["light"]), &[])?;

  let (child_id, _) =
    delegate_and_run(&stack, quick_edit_body(&manager), &["fake", "fake2"]).await?;
  assert_child_keeps_pool_and_member(&stack, &child_id, "light", &["fake", "fake2"]).await
}

/// With routing unset: the `calls.worker` pool target selects the member at delegation, and the work run launches on it.
#[tokio::test]
#[ignore = "integration"]
async fn a_calls_pool_worker_delegation_without_routing_launches_on_a_member() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![result_script("calls work done")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  stack.replace_config(home_config(&stack, &options, LIGHT_POOL_BACKENDS)?)?;

  let (child_id, _) =
    delegate_and_run(&stack, quick_edit_body(&manager), &["fake", "fake2"]).await?;
  assert_child_keeps_pool_and_member(&stack, &child_id, "light", &["fake", "fake2"]).await?;
  Ok(())
}

/// An explicit `--backend light` names the pool: the child keeps `light`, and the work run launches on one member of it.
#[tokio::test]
#[ignore = "integration"]
async fn a_named_pool_backend_launches_on_a_member_and_keeps_the_pool_id() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("named work done")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  stack.replace_config(home_config(&stack, &options, LIGHT_POOL_BACKENDS)?)?;
  let mut body = quick_edit_body(&manager);
  body["backend"] = json!("light");

  let (child_id, _) = delegate_and_run(&stack, body, &["fake", "fake2"]).await?;
  assert_child_keeps_pool_and_member(&stack, &child_id, "light", &["fake", "fake2"]).await
}

/// A routed verify: the router names `light` for the verify, and its run launches on one member of `light`.
#[tokio::test]
#[ignore = "integration"]
async fn a_routed_verify_delegation_launches_on_a_light_member() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, LIGHT_POOL_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["light"]), &[])?;
  let body = json!({"session_id": manager, "description": task_spec_markdown("confirm the change"), "task_type": "verify"});

  let (child_id, _) = delegate_and_run(&stack, body, &["fake", "fake2"]).await?;
  assert_child_keeps_pool_and_member(&stack, &child_id, "light", &["fake", "fake2"]).await
}

/// The review of a routed work run: the route names the pool, so the review takes a member of it that the work run did
/// not run on.
#[tokio::test]
#[ignore = "integration"]
async fn a_routed_pool_work_run_reviews_on_another_member() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented"), result_script("review ok")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, LIGHT_POOL_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["light"]), &[])?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let body = json!({
    "session_id": manager,
    "description": task_spec_markdown("add a marker file"),
    "task_type": "implement",
    "repo_path": repo.display().to_string(),
    "base_branch": "main",
  });

  let (child_id, work) = delegate_and_run(&stack, body, &["fake", "fake2"]).await?;
  let review = wait_for_review_of(&stack, &child_id, &work.id).await?;
  let work_member = work.backend.clone().unwrap_or_default();
  let review_member = review.backend.clone().unwrap_or_default();
  assert!(
    ["fake", "fake2"].contains(&review_member.as_str()) && review_member != work_member,
    "the review runs on {review_member:?}, want the pool member other than the work run's {work_member:?}"
  );
  assert_eq!(stack.wait_terminal(&child_id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// The review run that work run `work_run_id` registers, once it registers.
async fn wait_for_review_of(
  stack: &Stack,
  session_id: &str,
  work_run_id: &str,
) -> anyhow::Result<RunRecord> {
  let deadline = std::time::Instant::now() + TEST_DEADLINE;
  loop {
    let review = stack.run_records(session_id)?.into_iter().find(|run| {
      run.kind == RunKind::Review && run.review_of_run_id.as_deref() == Some(work_run_id)
    });
    if let Some(review) = review {
      return Ok(review);
    }
    anyhow::ensure!(
      std::time::Instant::now() < deadline,
      "work run {work_run_id} did not register its review"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

/// The body of a repo-backed implement delegation under `manager_id`.
fn implement_body(manager_id: &str, repo: &Path) -> Value {
  json!({
    "session_id": manager_id,
    "description": task_spec_markdown("add a marker file"),
    "task_type": "implement",
    "repo_path": repo.display().to_string(),
    "base_branch": "main",
  })
}

/// A routed work run whose route names the work pool while `calls.review` names a disjoint review pool: the review
/// takes a member of the review pool, never the route's pool.
#[tokio::test]
#[ignore = "integration"]
async fn a_routed_work_run_reviews_on_the_calls_review_pool() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented"), result_script("review ok")]);
  let options =
    ["fake", "fake2", "fake3", "fake4"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, SPLIT_POOL_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["workpool"]), &[])?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;

  let (child_id, work) =
    delegate_and_run(&stack, implement_body(&manager, &repo), &["fake", "fake2"]).await?;
  let review = wait_for_review_of(&stack, &child_id, &work.id).await?;
  let review_member = review.backend.clone().unwrap_or_default();
  assert!(
    ["fake3", "fake4"].contains(&review_member.as_str()),
    "the review runs on {review_member:?}, want a member of the calls.review pool"
  );
  assert_eq!(stack.wait_terminal(&child_id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// `calls.review` names a pool that holds the member the work run used: the reviewer is another member of that pool.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_pool_holding_the_work_member_reviews_on_its_other_member() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented"), result_script("review ok")]);
  let options = ["fake", "fake2", "fake3"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, OVERLAPPING_POOL_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["workpool"]), &[])?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;

  let (child_id, work) =
    delegate_and_run(&stack, implement_body(&manager, &repo), &["fake", "fake2"]).await?;
  let review = wait_for_review_of(&stack, &child_id, &work.id).await?;
  assert_eq!(
    review.backend.as_deref(),
    Some("fake3"),
    "the review skips the review pool's copy of the work member"
  );
  assert_eq!(stack.wait_terminal(&child_id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// With `calls.review` unset, a routed work run's review keeps the route's pool: another member of it.
#[tokio::test]
#[ignore = "integration"]
async fn an_unset_calls_review_reviews_on_the_routes_pool() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = Scripts::new(vec![result_script("implemented"), result_script("review ok")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let cfg = home_config(&stack, &options, ROUTE_ONLY_BACKENDS)?;
  let router_dir = tempfile::tempdir()?;
  install_router_on(&stack, cfg, router_dir.path(), &router_order_body(&["workpool"]), &[])?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;

  let (child_id, work) =
    delegate_and_run(&stack, implement_body(&manager, &repo), &["fake", "fake2"]).await?;
  let review = wait_for_review_of(&stack, &child_id, &work.id).await?;
  let review_member = review.backend.clone().unwrap_or_default();
  let work_member = work.backend.clone().unwrap_or_default();
  assert!(
    ["fake", "fake2"].contains(&review_member.as_str()) && review_member != work_member,
    "the review runs on {review_member:?}, want the route pool's member other than the work run's {work_member:?}"
  );
  assert_eq!(stack.wait_terminal(&child_id, &review.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// Trade-off 1: the router names a single model with no selectable login. The delegation answers 400 whose detail names
/// the model and its recovery time, and creates no child.
#[tokio::test]
#[ignore = "integration"]
async fn a_cooling_routed_model_refuses_the_delegation_with_its_recovery_time() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![result_script("unused")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), &router_order_body(&["fake2"]), &[])?;
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake2",
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&manager)).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  let detail = response["detail"].as_str().unwrap_or_default();
  assert!(
    detail.contains("pool 'fake2' has no selectable member") && detail.contains("recovers at"),
    "{response}"
  );
  assert!(response.get("session_id").is_none(), "no child is created: {response}");
  Ok(())
}

/// No member available: every pool member is cooling, so the delegation answers 400 and the
/// detail names each member's recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn every_backend_unavailable_returns_400_with_recovery_times() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), &router_order_body(&[ROTATION_POOL_ID]), &[])?;
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake",
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake2",
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&manager)).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  let detail = response["detail"].as_str().unwrap_or_default();
  assert!(
    detail.contains("pool 'pool' has no selectable member") && detail.contains("recovers at"),
    "{response}"
  );
  Ok(())
}

/// No routing section: with `backends.routing` unset, no router starts and the pool decides.
#[tokio::test]
#[ignore = "integration"]
async fn without_a_routing_section_no_router_starts_and_the_pool_decides() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pool work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), FAILING_ROUTER, &[])?;
  let mut cfg = stack.cfg.as_ref().clone();
  cfg.backends.routing = None; // the command would fail loudly if the code ever ran it
  stack.replace_config(cfg)?;

  let (status, delegated) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&manager)).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert!(
    meta.extra("route").is_none_or(Value::is_null),
    "the node carries no route: {:?}",
    meta.extra("route")
  );
  Ok(())
}

/// Pinned delegation: a delegation that names its backend never asks the router.
#[tokio::test]
#[ignore = "integration"]
async fn a_pinned_delegation_never_calls_the_router() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pinned work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), FAILING_ROUTER, &[])?;
  let mut body = quick_edit_body(&manager);
  body["backend"] = json!("fake2");

  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, "fake2");
  assert!(
    meta.extra("route").is_none_or(Value::is_null),
    "the node carries no route: {:?}",
    meta.extra("route")
  );
  Ok(())
}

/// Cold read: a cold-read delegation never asks the router, and its node carries no route.
#[tokio::test]
#[ignore = "integration"]
async fn a_cold_read_delegation_never_calls_the_router() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![answer_script("(1) answered.\n(7) CODES: none")]);
  let stack = cold_read_stack(&scripts, &["fake", "fake2"], &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), FAILING_ROUTER, &[])?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;

  let (child_id, _) = delegate_cold_read(&stack, &manager.id, &page).await?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert!(
    meta.extra("route").is_none_or(Value::is_null),
    "the node carries no route: {:?}",
    meta.extra("route")
  );
  Ok(())
}

/// Delegation cases: one routed verify request carries the chosen backend and route through
/// both the worker node metadata and its delegation card, and the router sees the manager's backend excluded.
#[tokio::test]
#[ignore = "integration"]
async fn routed_verify_delegation_persists_the_route_and_excludes_its_session_backend()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified")]);
  let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let stack = Stack::start_with(options, vec!["fake".to_string()]).await?;
  stack.write_access_key()?;
  let router_dir = tempfile::tempdir()?;
  let capture = router_dir.path().join("request.json");
  let calls = router_dir.path().join("calls.txt");
  install_router(
    &stack,
    router_dir.path(),
    "cat > \"$1\"\nprintf '%s\\n' started >> \"$2\"\nprintf '%s' '{\"routed\":true,\"backends\":[\"fake2\"],\"reason\":\"verify route\"}'",
    &[capture.display().to_string(), calls.display().to_string()],
  )?;
  let manager = stack.node("router-parent", None, TaskProfile::Manager, None).await?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(
      &manager.id,
      event_types::USER,
      "Take off and verify this work.",
      "user",
      json!({}),
    )
    .await?;

  let body = json!({
    "session_id": manager.id,
    "description": task_spec_markdown("confirm the change"),
    "task_type": "verify",
  });
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = delegated["session_id"].as_str().expect("the response names the worker");
  let run_id = delegated["run_id"].as_str().expect("the response names the work run");
  let meta = stack.store().load_task_meta(child_id).await?;
  assert_eq!(meta.backend, "fake2");
  assert_eq!(meta.extra("route"), Some(&json!({"backends": ["fake2"], "reason": "verify route"})));
  let events = stack.store().load_chat_events_sync(&manager.id)?;
  let card = events
    .iter()
    .find(|event| event["type"] == event_types::TASK_DELEGATED)
    .expect("the delegation card exists");
  assert_eq!(card["route"].to_value(), json!({"backends": ["fake2"], "reason": "verify route"}));

  let request: Value = serde_json::from_slice(&std::fs::read(capture)?)?;
  assert_eq!(request["role"], "verify");
  assert_eq!(request["text"], task_spec_markdown("confirm the change"));
  assert_eq!(request["session_backend"], "fake", "the manager's backend, which the router sees");
  assert_eq!(
    request["candidates"],
    json!([{"id": "fake2", "cooling_until": null}, {"id": ROTATION_POOL_ID, "cooling_until": null}])
  );
  assert_eq!(std::fs::read_to_string(calls)?, "started\n");
  assert_eq!(stack.wait_terminal(child_id, run_id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// A router failure does not fail the delegation: the implement takes the pool, and its node's route names the failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_router_failure_takes_the_pool_and_records_the_failure() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pool work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), FAILING_ROUTER, &[])?;

  let spec = task_spec_markdown("implement the change in /synthetic/host/result.md");
  let body = json!({"session_id": manager, "description": spec, "task_type": "implement"});
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "the pool's first member"
  );
  let route = meta.extra("route").expect("the node records its route");
  assert_eq!(route["backends"], json!([]));
  let reason = route["reason"].as_str().unwrap_or_default();
  assert!(reason.starts_with("router failed: ") && reason.contains("router boom"), "{route}");
  Ok(())
}

/// A verify whose router fails keeps the verify selection: the reviewer is the pool member the session does not run on.
#[tokio::test]
#[ignore = "integration"]
async fn a_verify_router_failure_takes_the_verify_selection() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(&stack, router_dir.path(), FAILING_ROUTER, &[])?;

  let body = json!({"session_id": manager, "description": task_spec_markdown("confirm the change"), "task_type": "verify"});
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake2")),
    "the pool member that is not the session's backend"
  );
  let reason = meta.extra("route").and_then(|route| route["reason"].as_str()).unwrap_or_default();
  assert!(reason.starts_with("router failed: "), "{reason}");
  Ok(())
}

/// A quick-edit the router does not list takes the pool, and its node's route says the router did not route it.
#[tokio::test]
#[ignore = "integration"]
async fn an_unrouted_quick_edit_takes_the_pool_and_records_why() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pool work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(
    &stack,
    router_dir.path(),
    &router_answer_body(
      json!({"routed": false, "backends": [], "reason": "quick-edit not routed"}),
    ),
    &[],
  )?;

  let (status, delegated) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&manager)).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "the pool's first member"
  );
  assert_eq!(
    meta.extra("route"),
    Some(&json!({"backends": [], "reason": "quick-edit not routed"}))
  );
  Ok(())
}

/// A verify the router does not list keeps the verify selection, and its node's route says why.
#[tokio::test]
#[ignore = "integration"]
async fn an_unrouted_verify_takes_the_verify_selection_and_records_why() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let router_dir = tempfile::tempdir()?;
  install_router(
    &stack,
    router_dir.path(),
    &router_answer_body(json!({"routed": false, "backends": [], "reason": "verify not routed"})),
    &[],
  )?;

  let body = json!({"session_id": manager, "description": task_spec_markdown("confirm the change"), "task_type": "verify"});
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake2")),
    "the pool member that is not the session's backend"
  );
  assert_eq!(meta.extra("route"), Some(&json!({"backends": [], "reason": "verify not routed"})));
  Ok(())
}

/// Which form a synthetic worker takes: a concrete backend the request named, or a pool-id session whose work run
/// names the member.
#[derive(Clone, Copy)]
enum WorkerForm {
  Direct,
  Pool,
}

/// A worker whose run ended on quota exhaustion, with its revision batch bound (`_interrupted_worker_run`). A pool-form
/// worker keeps the pool id on its session and records the member its run launches on. Returns the worker's id and the
/// run's id.
async fn interrupted_worker_run(
  stack: &Stack,
  parent: &str,
  task_type: TaskType,
  form: WorkerForm,
) -> anyhow::Result<(String, String)> {
  let (session_backend, member) = match form {
    WorkerForm::Direct => ("fake2", None),
    WorkerForm::Pool => (ROTATION_POOL_ID, Some("fake2")),
  };
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(parent.to_string()),
        profile: TaskProfile::Worker,
        task: Some(spec("do the work", Some(task_type))),
        name: Some("Synthetic worker".to_string()),
        backend: Some(session_backend.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  if let Some(member) = member {
    stack
      .store()
      .update_slot_fields(
        &worker.id,
        model_pool::OWNER,
        Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(member))]),
      )
      .await?;
  }
  let run = revision_run_on_quota(stack, &worker.id, "fake2").await?;
  Ok((worker.id, run))
}

/// Admit the review feedback to `worker` and finish its revision run `run-revision` as failed on `backend`. Returns the
/// run's id. A finished worker takes no user message, so the operator restore reopens it first; an open worker is
/// unchanged by that restore.
async fn revision_run_on_quota(
  stack: &Stack,
  worker: &str,
  backend: &str,
) -> anyhow::Result<String> {
  let operator = CallerIdentity::Operator { session_id: None };
  stack
    .completion
    .restore_task(worker, &format!("revise-{worker}"), "review revision", &operator)
    .await?;
  let feedback = stack
    .dispatch
    .admit_input(worker, event_types::USER, REVIEW_FEEDBACK, "user", json!({}))
    .await?;
  let input = feedback["id"].as_str().expect("an admitted input has an id").to_string();
  let record = RunRecord {
    backend: Some(backend.to_string()),
    model: Some("fake-model".to_string()),
    input_event_ids: vec![input],
    ..synthetic_run(worker, "run-revision", RunKind::Work)
  };
  register_run(stack, record, "do the work").await?;
  let failed = RunOutcome { exit_code: Some(1), ..RunOutcome::new(RunOutcomeKind::Failed) };
  stack.dispatch.finish_run(worker, "run-revision", failed).await?;
  Ok("run-revision".to_string())
}

/// The failover of a pool-chosen worker whose run ended on quota exhaustion: the member cools, the worker's own
/// `pool_member` moves to the next member, and a retry run on it binds the interrupted run's input batch and launches
/// with the feedback it answers.
async fn quota_failure_fails_over_to_the_next_member(task_type: TaskType) -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("retry done"), result_script("report noted")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (worker, run) =
    interrupted_worker_run(&stack, &manager.id, task_type, WorkerForm::Pool).await?;
  stack.adapter.record_quota_failure_for_test(&worker, &run, None);
  stack.adapter.after_worker_run_for_test(&worker, &run, "failed").await?;

  let interrupted = stack
    .run_records(&worker)?
    .into_iter()
    .find(|record| record.id == run)
    .expect("the run is recorded");
  let retry = stack
    .run_records(&worker)?
    .into_iter()
    .find(|record| record.retry_of_run_id.as_deref() == Some(run.as_str()))
    .expect("the failover registers a retry run");
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  assert_eq!(retry.model.as_deref(), Some("fake-model"));
  assert_eq!(retry.input_event_ids, interrupted.input_event_ids);
  assert_eq!(stack.wait_terminal(&worker, &retry.id).await?, RunOutcomeKind::Success);
  settle_node(&stack, &worker).await?;
  let first = scripts.builds().into_iter().next().expect("the retry launched a process");
  assert!(
    first.prompt_contains(REVIEW_FEEDBACK),
    "the retry's launch names the feedback it answers"
  );
  let meta = stack.store().load_task_meta(&worker).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the session keeps its pool");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake3")),
    "the session's own member moved"
  );
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  let failures: Vec<Value> = stack
    .child_reports(&manager.id)?
    .into_iter()
    .filter(|report| report["outcome"] == "failed")
    .collect();
  assert!(failures.is_empty(), "a failover sends no failure report: {failures:?}");
  settle_until(|| Ok(stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  assert!(cooled_until(&stack.pool, "fake2")?.is_some(), "the failed member cooled");
  // The retry's success wakes the parent in the background; wait for the turn it launches before the stack drops.
  settle_until(|| Ok(!stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.is_empty()))
    .await?;
  settle_node(&stack, &worker).await?;
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

/// A quota failure on an implement task's pool node fails over to the next member.
#[tokio::test]
#[ignore = "integration"]
async fn quota_failure_on_an_implement_pool_node_fails_over_to_the_next_member()
-> anyhow::Result<()> {
  quota_failure_fails_over_to_the_next_member(TaskType::Implement).await
}

/// A quota failure on a quick edit's pool node fails over to the next member.
#[tokio::test]
#[ignore = "integration"]
async fn quota_failure_on_a_quick_edit_pool_node_fails_over_to_the_next_member()
-> anyhow::Result<()> {
  quota_failure_fails_over_to_the_next_member(TaskType::QuickEdit).await
}

/// A quota failure on a script run's pool node fails over to the next member.
#[tokio::test]
#[ignore = "integration"]
async fn quota_failure_on_a_script_run_pool_node_fails_over_to_the_next_member()
-> anyhow::Result<()> {
  quota_failure_fails_over_to_the_next_member(TaskType::ScriptRun).await
}

/// A quota failure on a verify task's pool node fails over to the next member.
#[tokio::test]
#[ignore = "integration"]
async fn quota_failure_on_a_verify_pool_node_fails_over_to_the_next_member() -> anyhow::Result<()> {
  quota_failure_fails_over_to_the_next_member(TaskType::Verify).await
}

/// A stack whose config holds the rotate pool `auto` over `fake`, `fake2` and `fake3`, with `calls.verify: auto`.
async fn auto_verify_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
  let options = ["fake", "fake2", "fake3"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
  let stack = Stack::start_with(options.clone(), Vec::new()).await?;
  stack.write_access_key()?;
  stack.replace_config(home_config(&stack, &options, AUTO_VERIFY_BACKENDS)?)?;
  Ok(stack)
}

/// A manager session on the pool `auto` whose recorded member is `member`.
async fn auto_manager_on_member(stack: &Stack, member: &str) -> anyhow::Result<SessionMetadata> {
  let manager = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "auto-verify-parent".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Auto verify parent".to_string()),
        backend: Some("auto".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &manager.id,
      model_pool::OWNER,
      Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(member))]),
    )
    .await?;
  Ok(manager)
}

/// Acceptance ④, the first selection: an Auto session on `fake2` sends verify to `auto`; the child keeps the pool id
/// and its first run lands on another member.
#[tokio::test]
#[ignore = "integration"]
async fn a_verify_from_an_auto_session_selects_another_member() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified")]);
  let stack = auto_verify_stack(&scripts).await?;
  let manager = auto_manager_on_member(&stack, "fake2").await?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(
      &manager.id,
      event_types::USER,
      "Take off and verify this work.",
      "user",
      json!({}),
    )
    .await?;
  let body = json!({"session_id": manager.id, "description": task_spec_markdown("confirm the change"), "task_type": "verify"});

  let (child_id, run) = delegate_and_run(&stack, body, &["fake", "fake2", "fake3"]).await?;

  assert_eq!(
    run.backend.as_deref(),
    Some("fake"),
    "the verify leaves the session's member fake2 out"
  );
  let child = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(child.backend, "auto", "the child keeps the pool id");
  assert_eq!(child.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!("fake")));
  Ok(())
}

/// Acceptance ④, the quota switch: a verify child on `fake` ends on quota, and the switch also leaves the initiating
/// session's member `fake2` out, so the retry lands on `fake3`.
#[tokio::test]
#[ignore = "integration"]
async fn a_verify_quota_switch_leaves_the_initiating_sessions_member_out() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verified again")]);
  let stack = auto_verify_stack(&scripts).await?;
  let manager = auto_manager_on_member(&stack, "fake2").await?;
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "verify-worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(spec("confirm the change", Some(TaskType::Verify))),
        name: Some("Synthetic verify worker".to_string()),
        backend: Some("auto".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &worker.id,
      model_pool::OWNER,
      Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!("fake"))]),
    )
    .await?;
  let run = revision_run_on_quota(&stack, &worker.id, "fake").await?;
  stack.adapter.record_quota_failure_for_test(&worker.id, &run, None);
  stack.adapter.after_worker_run_for_test(&worker.id, &run, "failed").await?;

  let retry = stack
    .run_records(&worker.id)?
    .into_iter()
    .find(|record| record.retry_of_run_id.as_deref() == Some(run.as_str()))
    .expect("the quota failover registers a retry");
  assert_eq!(
    retry.backend.as_deref(),
    Some("fake3"),
    "the switch skips the session's member fake2"
  );
  assert_eq!(stack.wait_terminal(&worker.id, &retry.id).await?, RunOutcomeKind::Success);
  let child = stack.store().load_task_meta(&worker.id).await?;
  assert_eq!(child.backend, "auto", "the child keeps the pool id");
  assert_eq!(child.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!("fake3")));
  let parent = stack.store().load_task_meta(&manager.id).await?;
  assert_eq!(
    parent.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake2")),
    "the child's switch leaves the parent's member alone"
  );
  Ok(())
}

/// A priority pool's delegations take the declared subscription member while no reset or reading separates the options:
/// two quick edits delegated from one Auto session both run on `fake`.
#[tokio::test]
#[ignore = "integration"]
async fn a_priority_pool_delegation_keeps_the_declared_subscription_member_without_a_reset()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("distributed"), result_script("distributed")]);
  let options = ["fake", "fake2"]
    .map(|id| BackendOption {
      billing: Some(PoolBilling::Subscription),
      ..scripts.option(id, BACKEND_TYPE)
    })
    .to_vec();
  let members =
    ["fake", "fake2"].map(|backend| PoolMember { backend: backend.to_string() }).to_vec();
  let auto = PoolConfig {
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    rule: PoolRule::Priority,
    members,
    visible: true,
  };
  let stack = Stack::start_with_auto(options, Vec::new(), auto).await?;
  stack.write_access_key()?;
  let parent = auto_manager_on_member(&stack, "fake").await?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(&parent.id, event_types::USER, "Take off and delegate this.", "user", json!({}))
    .await?;

  let members = ["fake", "fake2"];
  let (first_id, first_run) =
    delegate_and_run(&stack, quick_edit_body(&parent.id), &members).await?;
  assert_eq!(
    first_run.backend.as_deref(),
    Some("fake"),
    "the subscription position starts at the list head"
  );
  // The request id derives from the description, so a second delegation needs its own description.
  let second_body = json!({"session_id": parent.id, "description": task_spec_markdown("run the second quick edit"), "task_type": "quick-edit"});
  let (second_id, second_run) = delegate_and_run(&stack, second_body, &members).await?;
  assert_eq!(
    second_run.backend.as_deref(),
    Some("fake"),
    "no reset separates the subscription options"
  );

  for (child_id, member) in [(first_id, "fake"), (second_id, "fake")] {
    let child = stack.store().load_task_meta(&child_id).await?;
    assert_eq!(child.backend, AUTO_POOL_ID, "the child keeps the pool id");
    assert_eq!(child.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!(member)));
  }
  Ok(())
}

/// A pool-id session switches in its own pool and never consults the route it kept: the retry runs on the pool's next
/// member, and one switch event is persisted.
#[tokio::test]
#[ignore = "integration"]
async fn quota_failover_of_a_pool_session_ignores_the_route_and_writes_one_system_event()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("route retry"), result_script("parent noted")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("route-failover-parent", None, TaskProfile::Manager, None).await?;
  let (worker, run) =
    interrupted_worker_run(&stack, &manager.id, TaskType::ScriptRun, WorkerForm::Pool).await?;
  let route = backend_pool::BackendRoute {
    backends: vec!["fake".to_string(), "fake3".to_string()],
    reason: "route before pool".to_string(),
  };
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .update_task_slot_fields_locked(
      &guard,
      &worker,
      backend_pool::METADATA_OWNER,
      Map::from_iter([("route".to_string(), json!(route))]),
    )
    .await?;
  drop(guard);
  stack.dispatch.set_executor(None);
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.adapter.record_quota_failure_for_test(&worker, &run, Some(resets_at));
  stack.adapter.after_worker_run_for_test(&worker, &run, "failed").await?;

  let retry = stack
    .run_records(&worker)?
    .into_iter()
    .find(|record| record.retry_of_run_id.as_deref() == Some(run.as_str()))
    .expect("the quota failover registered a retry");
  assert_eq!(
    retry.backend.as_deref(),
    Some("fake3"),
    "the session's own pool picks the next member"
  );
  let meta = stack.store().load_task_meta(&worker).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID);
  assert_eq!(meta.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!("fake3")));
  let switches = stack
    .store()
    .load_chat_events_sync(&worker)?
    .into_iter()
    .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
    .collect::<Vec<_>>();
  assert_eq!(switches.len(), 1, "one quota failover event is persisted: {switches:?}");
  assert_eq!(switches[0]["from"], "fake2");
  assert_eq!(switches[0]["to"], "fake3");
  assert_eq!(switches[0]["set"], ROTATION_POOL_ID);
  assert_eq!(switches[0]["recovers_at"], "2030-01-02T03:04+00:00");
  assert_eq!(stack.wait_terminal(&worker, &retry.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// A worker on `backend` under `parent`, with no route and no run.
async fn worker_on(
  stack: &Stack,
  parent: &str,
  backend: &str,
  task_type: TaskType,
) -> anyhow::Result<String> {
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(parent.to_string()),
        profile: TaskProfile::Worker,
        task: Some(spec("do the work", Some(task_type))),
        name: Some("Synthetic worker".to_string()),
        backend: Some(backend.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  Ok(worker.id)
}

/// A delegated worker on `fake3` whose route names only `fake3`, with its run `run-work` ended failed. The caller records
/// the run's member failure before it ends the run's chain.
async fn single_model_worker_with_failed_run(
  stack: &Stack,
  manager: &str,
) -> anyhow::Result<String> {
  let worker = worker_on(stack, manager, "fake3", TaskType::Implement).await?;
  let route = backend_pool::BackendRoute {
    backends: vec!["fake3".to_string()],
    reason: "design p=0.9".to_string(),
  };
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .update_task_slot_fields_locked(
      &guard,
      &worker,
      backend_pool::METADATA_OWNER,
      Map::from_iter([("route".to_string(), json!(route))]),
    )
    .await?;
  drop(guard);
  let run = RunRecord {
    backend: Some("fake3".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  register_run(stack, run, "do the work").await?;
  let failed = RunOutcome { exit_code: Some(1), ..RunOutcome::new(RunOutcomeKind::Failed) };
  stack.dispatch.finish_run(&worker, "run-work", failed).await?;
  Ok(worker)
}

/// Asserts the A1 contract for `worker`, a single-model child of `manager` on `model`, whose run `run_id` ended on a
/// member failure: no retry starts, the child keeps its model with no pool member, no failover event is written, the
/// model is recorded out, and the parent receives one failed report whose summary names the model and `reason_line`.
async fn assert_single_model_failure(
  stack: &Stack,
  manager: &str,
  worker: &str,
  run_id: &str,
  model: &str,
  reason_line: &str,
) -> anyhow::Result<()> {
  let retries =
    stack.run_records(worker)?.iter().filter(|record| record.retry_of_run_id.is_some()).count();
  assert_eq!(retries, 0, "no retry starts");
  let meta = stack.store().load_task_meta(worker).await?;
  assert_eq!(meta.backend, model, "the session keeps its model");
  assert!(
    meta.extra(model_pool::POOL_MEMBER_FIELD).is_none_or(Value::is_null),
    "no pool member is recorded"
  );
  assert!(quota_failover_events(stack, worker)?.is_empty(), "no quota failover event");
  assert!(cooled_until(&stack.pool, model)?.is_some(), "the model is recorded out");
  settle_until(|| Ok(stack.child_reports(manager)?.len() == 1)).await?;
  let reports = stack.child_reports(manager)?;
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains(&format!("pool '{model}' has no selectable member:"))
      && summary.contains(reason_line),
    "{reports:?}"
  );
  // The failed report is the parent's one notice for this run: a worker's end sends no run-error notice on top of it.
  let notice_id = charliebot_store::control_events::stable_run_error_notice_id(worker, run_id);
  let run_error_notices = stack
    .run_event_values(manager)?
    .into_iter()
    .filter(|event| {
      event["type"] == event_types::AGENT_MESSAGE
        && event["id"].as_str() == Some(notice_id.as_str())
    })
    .count();
  assert_eq!(run_error_notices, 0, "the failed report is the parent's only notice for the run");
  Ok(())
}

/// Acceptance A1(a): a delegated single-model child whose run ends on quota keeps its model and fails. The parent's report
/// names the model and its recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn a_routed_single_model_run_on_quota_fails_and_reports_the_model_and_its_recovery_time()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = single_model_worker_with_failed_run(&stack, &manager.id).await?;
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.adapter.record_quota_failure_for_test(&worker, "run-work", Some(resets_at));
  stack.adapter.after_worker_run_for_test(&worker, "run-work", "failed").await?;
  assert_single_model_failure(
    &stack,
    &manager.id,
    &worker,
    "run-work",
    "fake3",
    "quota_error, recovers at 2030-01-02T03:04",
  )
  .await?;
  settle_node(&stack, &manager.id).await
}

/// Acceptance A1(f): an access refusal ends a single-model child's run the same way a quota end does. The refusal states no
/// reset, so the model recovers at the default cooldown.
#[tokio::test]
#[ignore = "integration"]
async fn a_single_model_run_refused_for_access_fails_and_reports_the_model() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = single_model_worker_with_failed_run(&stack, &manager.id).await?;
  stack.adapter.record_failure_class_for_test(
    &worker,
    "run-work",
    charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED,
  );
  stack.adapter.after_worker_run_for_test(&worker, "run-work", "failed").await?;
  assert_single_model_failure(
    &stack,
    &manager.id,
    &worker,
    "run-work",
    "fake3",
    "access_refused, recovers at",
  )
  .await?;
  settle_node(&stack, &manager.id).await
}

/// Acceptance A1(e): a single-model child whose model is out when its turn starts ends the turn failed. Its parent receives
/// the failure report with the model and its recovery time, and the report archives the child.
#[tokio::test]
#[ignore = "integration"]
async fn a_single_model_child_out_at_turn_start_reports_its_model_to_the_parent()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = worker_on(&stack, &manager.id, "fake3", TaskType::QuickEdit).await?;
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake3",
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    Some(resets_at),
  )?;
  stack
    .dispatch
    .admit_input(&worker, event_types::USER, "start the turn", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(&worker).await?;

  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains("pool 'fake3' has no selectable member:")
      && summary.contains("quota_error, recovers at 2030-01-02T03:04"),
    "{reports:?}"
  );
  assert_eq!(stack.store().task_state(&worker)?, "archived", "the report archives the child");
  settle_node(&stack, &manager.id).await
}

/// Acceptance A3: a pool-bound child whose members are all out when its turn starts ends the turn with its exhausted error
/// and sends its parent no report.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_child_out_at_turn_start_sends_its_parent_no_report() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = worker_on(&stack, &manager.id, ROTATION_POOL_ID, TaskType::QuickEdit).await?;
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  for member in ["fake2", "fake3"] {
    stack.pool.record_member_failure(
      &*stack.features.config.get()?,
      member,
      charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
      "synthetic quota error",
      Some(resets_at),
    )?;
  }
  stack
    .dispatch
    .admit_input(&worker, event_types::USER, "start the turn", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(&worker).await?;

  settle_node(&stack, &worker).await?;
  let errors = stack
    .run_event_values(&worker)?
    .into_iter()
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .count();
  assert_eq!(errors, 1, "the exhausted turn ends with one error");
  assert!(
    stack.child_reports(&manager.id)?.is_empty(),
    "a pool child's exhausted turn sends its parent no report"
  );
  settle_node(&stack, &manager.id).await
}

/// Defect B (approver): a single-model `calls.review` whose review run runs out names its model and recovery time in the
/// failure report. The report comes from the review branch, which a review of the work run reaches once an earlier review of
/// that run has succeeded.
#[tokio::test]
#[ignore = "integration"]
async fn a_single_model_review_that_runs_out_names_its_model_and_recovery_time()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("unused")]);
  let options = ["fake", "fake2", "fake3"]
    .map(|id| BackendOption { model: "fake-model".to_string(), ..scripts.option(id, BACKEND_TYPE) })
    .to_vec();
  let stack = Stack::start_with(options.clone(), Vec::new()).await?;
  stack.write_access_key()?;
  stack.replace_config(home_config(&stack, &options, "  calls:\n    review: fake2\n")?)?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = worker_on(&stack, &manager.id, "fake", TaskType::Implement).await?;
  let work = RunRecord {
    backend: Some("fake".to_string()),
    ..synthetic_run(&worker, "run-work", RunKind::Work)
  };
  register_run(&stack, work, "do the work").await?;
  stack.dispatch.finish_run(&worker, "run-work", RunOutcome::new(RunOutcomeKind::Success)).await?;
  let review = |run_id: &str| RunRecord {
    backend: Some("fake2".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(&worker, run_id, RunKind::Review)
  };
  register_run(&stack, review("run-review-first"), "review of work run run-work").await?;
  stack
    .dispatch
    .finish_run(&worker, "run-review-first", RunOutcome::new(RunOutcomeKind::Success))
    .await?;
  register_run(&stack, review("run-review-quota"), "review of work run run-work").await?;
  let failed = RunOutcome { exit_code: Some(1), ..RunOutcome::new(RunOutcomeKind::Failed) };
  stack.dispatch.finish_run(&worker, "run-review-quota", failed).await?;
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.adapter.record_quota_failure_for_test(&worker, "run-review-quota", Some(resets_at));
  stack.adapter.after_worker_run_for_test(&worker, "run-review-quota", "failed").await?;

  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains("pool 'fake2' has no selectable member:")
      && summary.contains("quota_error, recovers at 2030-01-02T03:04"),
    "{reports:?}"
  );
  settle_node(&stack, &manager.id).await
}

/// A fresh worker run and its retry launch without reading the handoff note file in their run directories. The decoy is
/// text no worker launch may carry, so a read by either run would reach its launch text.
///
/// The fresh run's success starts a review whose success closes the worker, and a closed worker launches no run. A
/// registered run that has not ended blocks that close. So the retry is registered while the fresh run waits at the
/// gate, after the fresh run's launch text is written, and the worker is still open when the retry launches.
#[tokio::test]
#[ignore = "integration"]
async fn a_fresh_worker_run_and_its_retry_never_read_a_handoff_note() -> anyhow::Result<()> {
  const DECOY: &str = "decoy handoff note that no worker launch reads";
  let gate_dir = tempfile::tempdir()?;
  let gate = gate_dir.path().join("release");
  let script = format!(
    "while [ ! -e '{}' ]; do sleep 0.05; done; {}",
    gate.display(),
    result_script("worker done")
  );
  let stack = Stack::start(&script).await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(spec("do the work", Some(TaskType::Implement))),
        name: Some("Synthetic worker".to_string()),
        backend: Some(BACKEND_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let input = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Continue the work.", "user", json!({}))
    .await?;
  let fresh = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    input_event_ids: vec![input["id"].as_str().expect("an admitted input has an id").to_string()],
    ..synthetic_run(&worker.id, "run-fresh", RunKind::Work)
  };
  let retry = RunRecord {
    id: "run-retry".to_string(),
    retry_of_run_id: Some(fresh.id.clone()),
    ..fresh.clone()
  };
  let write_decoy = |run_id: &str| {
    std::fs::write(stack.store().run_dir(&worker.id, run_id).join(HANDOFF_NOTE_FILENAME), DECOY)
  };

  register_run(&stack, fresh, "do the work").await?;
  write_decoy("run-fresh")?;
  stack.adapter.call(&worker.id, &[], Some("run-fresh")).await?;
  // A launch writes its launch text before its process starts. A recorded pid shows that the fresh run launched
  // before the retry existed, so the fresh run does not continue from the retry's record.
  settle_until(|| {
    Ok(stack.store().read_run_sync(&worker.id, "run-fresh")?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  register_run(&stack, retry, "do the work").await?;
  write_decoy("run-retry")?;
  std::fs::write(&gate, "")?;

  assert_eq!(
    stack.wait_terminal(&worker.id, "run-fresh").await?,
    RunOutcomeKind::Success,
    "run-fresh succeeds"
  );
  // The dispatch that follows each worker run launches the queued retry once no run of the node is live. When that
  // dispatch has launched it, this call finds the run launched and starts nothing.
  stack.adapter.call(&worker.id, &[], Some("run-retry")).await?;
  assert_eq!(
    stack.wait_terminal(&worker.id, "run-retry").await?,
    RunOutcomeKind::Success,
    "run-retry succeeds"
  );
  for run_id in ["run-fresh", "run-retry"] {
    let launch = std::fs::read_to_string(
      stack.store().run_dir(&worker.id, run_id).join(LAUNCH_TEXT_FILENAME),
    )?;
    assert!(!launch.contains(DECOY), "{run_id} launched with the handoff note file: {launch}");
  }
  settle_node(&stack, &worker.id).await?;
  settle_node(&stack, &manager.id).await
}

/// The dispatch note of a bound round. The round's goal holds it under a `Session note` heading, as `round_task_spec`
/// writes the goal.
const DISPATCH_NOTE: &str = "synthetic dispatch note: the decoupling findings stay in one record";

/// A bound round whose run fails over on quota twice. Each launch prompt of the chain holds the dispatch note once, and
/// each retry's prompt is its switch note followed by the prompt its original run launched with.
///
/// The round is a prompt task with no repository, as `round_task_spec` writes one. An improve host or a worktree would
/// send the launch elsewhere or add a binding that a retry words differently, so neither is set: the note reaches the
/// prompt through the goal alone.
#[tokio::test]
#[ignore = "integration"]
async fn a_bound_round_note_reaches_each_failover_retry_once() -> anyhow::Result<()> {
  let quota_exit = events_script(&[claude_error_result(json!(402), AIGW_SPENT_QUOTA)], 1);
  let scripts = Scripts::new(vec![
    quota_exit.clone(),
    quota_exit,
    result_script("round done"),
    result_script("report noted"),
  ]);
  let mut options = ["fake", "fake2", "fake3"]
    .map(|id| BackendOption { model: "fake-model".to_string(), ..scripts.option(id, BACKEND_TYPE) })
    .to_vec();
  options.push(scripts.option(PARENT_BACKEND, BACKEND_TYPE));
  let members = ["fake", "fake2", "fake3"].map(str::to_string).to_vec();
  let stack = Stack::start_with(options, members).await?;
  stack.write_access_key()?;
  let manager = stack.node_on("root", None, TaskProfile::Manager, None, PARENT_BACKEND).await?;
  let goal = format!("Synthetic round prompt.\n\n## Session note\n\n{DISPATCH_NOTE}\n");
  let task = TaskSpec {
    goal: goal.clone(),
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
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(task),
        name: None,
        backend: Some(ROTATION_POOL_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let backends = Arc::clone(&stack.pool);
  let first = backends
    .selector(&stack.cfg)
    .select(ROTATION_POOL_ID, &SelectionContext::new(UtcDateTime::now()))?
    .choice
    .expect("the pool selects a first member")
    .option
    .id;
  stack
    .store()
    .update_slot_fields(
      &worker.id,
      model_pool::OWNER,
      Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(first))]),
    )
    .await?;
  let admitted = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "implement this input batch", "user", json!({}))
    .await?;
  let record = RunRecord {
    backend: Some(first),
    model: Some("fake-model".to_string()),
    input_event_ids: vec![
      admitted["id"].as_str().expect("an admitted input has an id").to_string(),
    ],
    ..synthetic_run(&worker.id, "run-original", RunKind::Work)
  };
  register_run(&stack, record, &goal).await?;
  stack.adapter.launch(&worker.id, "run-original")?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-original").await?, RunOutcomeKind::Failed);
  let first_retry = wait_for_retry(&stack, &worker.id, "run-original")
    .await?
    .context("the quota end fails over")?;
  assert_eq!(stack.wait_terminal(&worker.id, &first_retry.id).await?, RunOutcomeKind::Failed);
  let second_retry = wait_for_retry(&stack, &worker.id, &first_retry.id)
    .await?
    .context("the first retry's quota end fails over")?;
  assert_eq!(stack.wait_terminal(&worker.id, &second_retry.id).await?, RunOutcomeKind::Success);

  let launch = |run_id: &str| -> anyhow::Result<String> {
    Ok(std::fs::read_to_string(
      stack.store().run_dir(&worker.id, run_id).join(LAUNCH_TEXT_FILENAME),
    )?)
  };
  let original = launch("run-original")?;
  let first_prompt = launch(&first_retry.id)?;
  let second_prompt = launch(&second_retry.id)?;
  let counts =
    [&original, &first_prompt, &second_prompt].map(|prompt| prompt.matches(DISPATCH_NOTE).count());
  assert_eq!(
    counts,
    [1, 1, 1],
    "each launch prompt holds the dispatch note once: original, first retry, second retry"
  );
  for (retry, prompt, previous) in [
    (&first_retry, &first_prompt, "run-original"),
    (&second_retry, &second_prompt, first_retry.id.as_str()),
  ] {
    let switch = prompt.strip_suffix(original.as_str()).with_context(|| {
      format!("{} launches its switch note before the original prompt: {prompt}", retry.id)
    })?;
    assert!(switch.contains(previous), "{} names the run it continues: {switch}", retry.id);
  }
  settle_node(&stack, &worker.id).await?;
  settle_node(&stack, &manager.id).await
}

/// Write the revision run's events log: a read with its result, then a bash call still in progress. The handoff note
/// summarizes it.
fn write_run_events(stack: &Stack, worker: &str, run: &str) -> anyhow::Result<()> {
  let events = [
    json!({"type":"assistant","message":{"content":[
      {"type":"text","text":"I read the entry point."},
      {"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/synthetic/src/main.rs"}}
    ]}}),
    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"fn main() {}"}]}}),
    json!({"type":"assistant","message":{"content":[
      {"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"cargo test -p cron"}}
    ]}}),
  ];
  let dir = stack.store().run_dir(worker, run);
  std::fs::create_dir_all(&dir)?;
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  std::fs::write(dir.join(run_records::RUN_EVENTS_NAME), format!("{lines}\n"))?;
  Ok(())
}

/// Test ③: a worker that inherits an Auto session's pool id fails over within Auto when its run ends on quota. The
/// worker takes the first Auto member; that member cools, the node moves to the next Auto member and not to the
/// rotation pool, and the switch record sits in the worker's own chat with the handoff summary from the run's events
/// log.
#[tokio::test]
#[ignore = "integration"]
async fn an_inherited_worker_fails_over_to_the_next_auto_member() -> anyhow::Result<()> {
  // The delegation launches the worker's first run, which takes the first script; the retry takes the second.
  let scripts = Scripts::new(vec![result_script("retry done"), result_script("retry done")]);
  let options = ["fake", "fake2", "fake3"]
    .map(|id| BackendOption {
      model: "fake-model".to_string(),
      billing: Some(PoolBilling::Subscription),
      ..scripts.option(id, BACKEND_TYPE)
    })
    .to_vec();
  let members =
    ["fake", "fake2", "fake3"].map(|backend| PoolMember { backend: backend.to_string() }).to_vec();
  let auto = PoolConfig {
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    rule: PoolRule::Priority,
    members,
    visible: true,
  };
  let stack = Stack::start_with_auto(options, Vec::new(), auto).await?;
  stack.write_access_key()?;
  let parent = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "auto-parent".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Auto parent".to_string()),
        backend: Some(AUTO_POOL_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  stack
    .store()
    .update_slot_fields(
      &parent.id,
      model_pool::OWNER,
      Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!("fake"))]),
    )
    .await?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(&parent.id, event_types::USER, "Take off and delegate this.", "user", json!({}))
    .await?;

  let (status, delegated) =
    post_delegate(&routes::routes(&stack.tasks), quick_edit_body(&parent.id)).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let worker = text(&delegated, "session_id")?;
  let meta = stack.store().load_task_meta(&worker).await?;
  assert_eq!(meta.backend, AUTO_POOL_ID, "the worker takes the pool id and picks its own member");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "the subscription position starts at the list head, so the worker takes fake"
  );

  // The delegated first run finishes before the review feedback arrives, so the revision starts from a settled worker.
  settle_node(&stack, &worker).await?;
  let run = revision_run_on_quota(&stack, &worker, "fake").await?;
  write_run_events(&stack, &worker, &run)?;
  stack.adapter.record_quota_failure_for_test(&worker, &run, None);
  stack.adapter.after_worker_run_for_test(&worker, &run, "failed").await?;

  let interrupted = stack
    .run_records(&worker)?
    .into_iter()
    .find(|record| record.id == run)
    .expect("the run is recorded");
  let retry = stack
    .run_records(&worker)?
    .into_iter()
    .find(|record| record.retry_of_run_id.as_deref() == Some(run.as_str()))
    .expect("the failover registers a retry run");
  assert_eq!(retry.backend.as_deref(), Some("fake2"), "the next Auto member runs the retry");
  assert_eq!(retry.input_event_ids, interrupted.input_event_ids);
  let outcome = stack.wait_terminal(&worker, &retry.id).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &worker, &retry.id)?);
  settle_node(&stack, &worker).await?;
  let worker_meta = stack.store().load_task_meta(&worker).await?;
  assert_eq!(worker_meta.backend, AUTO_POOL_ID, "the worker keeps its pool");
  assert_eq!(
    worker_meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake2")),
    "the worker's own member moved"
  );
  let parent_meta = stack.store().load_task_meta(&parent.id).await?;
  assert_eq!(
    parent_meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "the child's switch leaves the parent's member alone"
  );
  assert!(cooled_until(&stack.pool, "fake")?.is_some(), "the spent member is recorded out");

  let switches: Vec<Value> =
    quota_failover_events(&stack, &worker)?.iter().map(|event| event.to_value()).collect();
  assert_eq!(switches.len(), 1, "one switch record in the worker's own chat: {switches:?}");
  assert_eq!(switches[0]["from"], "fake");
  assert_eq!(switches[0]["to"], "fake2");
  assert_eq!(switches[0]["set"], AUTO_POOL_ID);
  assert_eq!(switches[0]["summary"], handoff::SUMMARY_OK);

  let launches = scripts.builds();
  assert!(
    launches[0].prompt_contains("run the quick edit"),
    "the delegated first run takes the first script"
  );
  let retry_launch = launches
    .into_iter()
    .find(|build| build.prompt_contains(REVIEW_FEEDBACK))
    .expect("the retry launched with the feedback it answers");
  assert!(
    retry_launch
      .prompt_contains("this task switched from backend fake to fake2 after fake spent its quota"),
    "the retry's launch carries the switch note"
  );
  let failed_dir = stack.store().run_dir(&worker, &run).display().to_string();
  assert!(
    retry_launch.prompt_contains(&failed_dir),
    "the note names the failed run's directory: {failed_dir}"
  );
  let task_spec = stack.store().run_task_spec_path(&worker, &run);
  assert!(task_spec.is_file(), "the failed run pinned its task spec: {}", task_spec.display());
  assert!(
    retry_launch.prompt_contains(&task_spec.display().to_string()),
    "the note names the failed run's task spec: {}",
    task_spec.display()
  );
  assert!(
    retry_launch.prompt_contains("files: /synthetic/src/main.rs"),
    "the summary comes from the run's events log"
  );
  Ok(())
}

/// Acceptance 1: a delegation that names a pool id is accepted. The child session keeps the pool id and records the
/// member the pool selects, and the work run launches on that member.
#[tokio::test]
#[ignore = "integration"]
async fn a_delegation_naming_a_pool_keeps_the_pool_and_runs_on_its_member() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("pool work done")]);
  let (stack, manager) = delegating_manager(&scripts, &["fake", "fake2"]).await?;
  let body = json!({
    "session_id": manager,
    "description": task_spec_markdown("run the quick edit"),
    "task_type": "quick-edit",
    "backend": ROTATION_POOL_ID,
  });
  let (status, delegated) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{delegated}");
  let child_id = text(&delegated, "session_id")?;
  let run_id = text(&delegated, "run_id")?;
  let meta = stack.store().load_task_meta(&child_id).await?;
  assert_eq!(meta.backend, ROTATION_POOL_ID, "the child keeps the pool id the request named");
  assert_eq!(
    meta.extra(model_pool::POOL_MEMBER_FIELD),
    Some(&json!("fake")),
    "the pool's first member runs it"
  );
  let outcome = stack.wait_terminal(&child_id, &run_id).await?;
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", error_text(&stack, &child_id, &run_id)?);
  let run = stack
    .store()
    .read_run_sync(&child_id, &run_id)?
    .expect("the delegation registers its work run");
  assert_eq!(run.backend.as_deref(), Some("fake"), "the run names the member, never the pool");
  assert_eq!(run.model.as_deref(), Some("fake-model"));
  assert_eq!(scripts.builds().len(), 1, "the run launched");
  Ok(())
}

/// A node whose delegation named its backend records the member out and reports the quota error: no retry starts and
/// no other member is consulted. Acceptance 3.
#[tokio::test]
#[ignore = "integration"]
async fn an_explicitly_named_worker_records_it_out_and_is_not_failed_over() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("report noted")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (worker, run) =
    interrupted_worker_run(&stack, &manager.id, TaskType::Implement, WorkerForm::Direct).await?;
  stack.adapter.record_quota_failure_for_test(&worker, &run, None);
  stack.adapter.after_worker_run_for_test(&worker, &run, "failed").await?;

  assert!(
    stack.run_records(&worker)?.iter().all(|record| record.retry_of_run_id.is_none()),
    "no retry starts"
  );
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "the failure is reported once: {reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains("pool 'fake2' has no selectable member:")
      && summary.contains("quota_error, recovers at"),
    "a named single-model run reports its model and recovery time: {reports:?}"
  );
  assert!(
    cooled_until(&stack.pool, "fake2")?.is_some(),
    "an explicitly named run records its member out"
  );
  settle_until(|| Ok(stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  assert_eq!(stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len(), 1);
  Ok(())
}

/// With the next member cooling too, no retry starts, and the parent's report names each member's recovery time.
#[tokio::test]
#[ignore = "integration"]
async fn failover_with_every_member_cooling_reports_each_recovery_time() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("report noted")]);
  let stack = failover_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (worker, run) =
    interrupted_worker_run(&stack, &manager.id, TaskType::Implement, WorkerForm::Pool).await?;
  let fake3_reset =
    UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake3",
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    Some(fake3_reset),
  )?;
  let fake2_reset =
    UtcDateTime::parse("2030-01-02T02:00:00+00:00").expect("a fixed instant parses");
  stack.adapter.record_quota_failure_for_test(&worker, &run, Some(fake2_reset));
  stack.adapter.after_worker_run_for_test(&worker, &run, "failed").await?;

  assert!(
    stack.run_records(&worker)?.iter().all(|record| record.retry_of_run_id.is_none()),
    "no retry starts"
  );
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "the failure is reported once: {reports:?}");
  let summary = reports[0]["summary"].as_str().expect("the report names the recovery times");
  assert!(
    summary.contains(
      "pool 'pool' has no selectable member:\n- fake2: quota_error, recovers at 2030-01-02T02:00"
    ) && summary.contains("- fake3: quota_error, recovers at 2030-01-02T03:04"),
    "{summary}"
  );
  settle_until(|| Ok(stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  assert_eq!(stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.len(), 1);
  Ok(())
}

// ---------------------------------------------------------------------------
// Temporary backend failures over the backend pool (the worker-path cases)
// ---------------------------------------------------------------------------

/// The capacity message that a backend's `error` event carries, and the message of the named-backend cases.
const CAPACITY_MESSAGE: &str = "Selected model is at capacity. Please try a different model.";

/// A worker whose first run ended on scripted events, as `_launch_worker_error_event` leaves it. `_root` holds the
/// run's repository and worktree directories, which the retry starts in.
struct ErrorEventRun {
  stack: Stack,
  manager_id: String,
  worker_id: String,
  first_backend: String,
  failed: RunRecord,
  outcome: RunOutcomeKind,
  _root: tempfile::TempDir,
}

/// A script that prints each event as one JSON line, then exits with `code`, as a worker process does.
fn events_script(events: &[Value], code: i32) -> String {
  let mut lines: Vec<String> = events
    .iter()
    .map(|event| format!("printf '%s\\n' '{}'", event.to_string().replace('\'', r"'\''")))
    .collect();
  lines.push(format!("exit {code}"));
  lines.join("\n")
}

/// An `error` event as a backend writes it: a message and its content.
fn error_event(message: &str, content: &str) -> Value {
  json!({"type": event_types::ERROR, "message": message, "content": content})
}

/// A Claude Code `result` event that ends in an error, with its `api_error_status` (a number, or null when absent).
fn claude_error_result(api_error_status: Value, result: &str) -> Value {
  json!({"type": event_types::RESULT, "is_error": true, "api_error_status": api_error_status, "result": result})
}

/// Where an error-event worker's first run is chosen: a named backend, the rotate pool `ROTATION_POOL_ID`, or the
/// priority pool `AUTO_POOL_ID`. Each pool holds `fake` and `fake2`, in that order.
#[derive(Clone, Copy)]
enum ErrorEventPool {
  Named,
  Rotate,
  Priority,
}

/// Launch a rotate-pool or named worker's first run, as `launch_error_event_worker_on` does.
async fn launch_error_event_worker(
  first_events: &[Value],
  pool_chosen: bool,
) -> anyhow::Result<ErrorEventRun> {
  let pool = if pool_chosen { ErrorEventPool::Rotate } else { ErrorEventPool::Named };
  launch_error_event_worker_on(first_events, pool).await
}

/// Launch an implement worker's first run, which prints `first_events` and exits 1, and wait for it to end. A
/// pool-chosen worker takes the pool's first member; a named worker takes `fake`. The retry on the next member prints
/// one assistant line and exits 1, and the manager's turn after the failure report prints one result.
async fn launch_error_event_worker_on(
  first_events: &[Value],
  pool: ErrorEventPool,
) -> anyhow::Result<ErrorEventRun> {
  let retry_events = [
    json!({"type": event_types::ASSISTANT, "message": {"content": [{"type": "text", "text": "retry stopped"}]}}),
  ];
  let launches = [events_script(first_events, 1), events_script(&retry_events, 1)];
  launch_scripted_worker(&launches, pool).await
}

/// The same-backend reruns that a temporary failure takes before the bound is spent. `backend_retry::MAX_TEMPORARY_RETRIES`
/// holds the bound and is crate-private, so this integration test states the same count.
const TEMPORARY_RERUNS: usize = 3;

/// Launch a named worker whose every launch ends on `event`, a temporary failure: the first run and each same-backend
/// rerun, so the bound is spent and the run fails to its parent.
async fn launch_named_temporary_worker(event: &Value) -> anyhow::Result<ErrorEventRun> {
  let launch = events_script(std::slice::from_ref(event), 1);
  launch_scripted_worker(&vec![launch; 1 + TEMPORARY_RERUNS], ErrorEventPool::Named).await
}

/// The parent manager's own model in the worker failure tests.
const PARENT_BACKEND: &str = "parent-model";

/// Launch an implement worker whose launches run `launches` in order, then the manager's turn after the failure report
/// prints one result. A pool-chosen worker takes the pool's first member; a named worker takes `fake`.
async fn launch_scripted_worker(
  launches: &[String],
  pool: ErrorEventPool,
) -> anyhow::Result<ErrorEventRun> {
  let mut all = launches.to_vec();
  all.push(result_script("manager noted"));
  let scripts = Scripts::new(all);
  let mut options = ["fake", "fake2"]
    .map(|id| BackendOption { model: "fake-model".to_string(), ..scripts.option(id, BACKEND_TYPE) })
    .to_vec();
  options.push(scripts.option(PARENT_BACKEND, BACKEND_TYPE));
  let stack = match pool {
    ErrorEventPool::Named | ErrorEventPool::Rotate => {
      Stack::start_with(options, vec!["fake".to_string(), "fake2".to_string()]).await?
    }
    ErrorEventPool::Priority => {
      let options = options
        .into_iter()
        .map(|option| BackendOption { billing: Some(PoolBilling::Subscription), ..option })
        .collect();
      let members =
        ["fake", "fake2"].map(|backend| PoolMember { backend: backend.to_string() }).to_vec();
      let auto = PoolConfig {
        id: AUTO_POOL_ID.to_string(),
        label: "Auto".to_string(),
        rule: PoolRule::Priority,
        members,
        visible: true,
      };
      Stack::start_with_auto(options, Vec::new(), auto).await?
    }
  };
  stack.write_access_key()?;
  let manager = stack.node_on("root", None, TaskProfile::Manager, None, PARENT_BACKEND).await?;
  let pool_id = match pool {
    ErrorEventPool::Named => None,
    ErrorEventPool::Rotate => Some(ROTATION_POOL_ID),
    ErrorEventPool::Priority => Some(AUTO_POOL_ID),
  };
  let (session_backend, first_backend) = match pool_id {
    Some(pool_id) => {
      let backends = Arc::clone(&stack.pool);
      let member = backends
        .selector(&stack.cfg)
        .select(pool_id, &SelectionContext::new(UtcDateTime::now()))?
        .choice
        .expect("the pool selects a first member")
        .option
        .id;
      (pool_id.to_string(), member)
    }
    None => ("fake".to_string(), "fake".to_string()),
  };

  let root = tempfile::tempdir()?;
  let (repo, worktree) = (root.path().join("repo"), root.path().join("worktree"));
  std::fs::create_dir(&repo)?;
  std::fs::create_dir(&worktree)?;
  let task = TaskSpec {
    goal: "implement the requested change".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(task),
        name: None,
        backend: Some(session_backend.clone()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  if pool_id.is_some() {
    stack
      .store()
      .update_slot_fields(
        &worker.id,
        model_pool::OWNER,
        Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(first_backend))]),
      )
      .await?;
  }
  let admitted = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "implement this input batch", "user", json!({}))
    .await?;
  let record = RunRecord {
    backend: Some(first_backend.clone()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    branch_name: Some("charliebot/task-test".to_string()),
    worktree_path: Some(worktree.display().to_string()),
    input_event_ids: vec![
      admitted["id"].as_str().expect("an admitted input has an id").to_string(),
    ],
    ..synthetic_run(&worker.id, "run-initial", RunKind::Work)
  };
  register_run(&stack, record, "implement the requested change").await?;
  stack.adapter.launch(&worker.id, "run-initial")?;
  let outcome = stack.wait_terminal(&worker.id, "run-initial").await?;
  let failed = stack
    .run_records(&worker.id)?
    .into_iter()
    .find(|run| run.id == "run-initial")
    .expect("the first run is recorded");
  Ok(ErrorEventRun {
    stack,
    manager_id: manager.id,
    worker_id: worker.id,
    first_backend,
    failed,
    outcome,
    _root: root,
  })
}

/// The retry that a failover registers for `run_id`, or `None` when none starts within ten seconds.
async fn wait_for_retry(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<Option<RunRecord>> {
  let deadline = std::time::Instant::now() + Duration::from_secs(10);
  loop {
    let retry = stack
      .run_records(session_id)?
      .into_iter()
      .find(|run| run.retry_of_run_id.as_deref() == Some(run_id));
    if retry.is_some() || std::time::Instant::now() >= deadline {
      return Ok(retry);
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

fn quota_failover_events(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<ChatEvent>> {
  Ok(
    stack
      .run_events(session_id)?
      .into_iter()
      .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
      .collect(),
  )
}

/// The failover of a pool-chosen worker whose first run ended on a temporary error or a spent quota: the member cools,
/// the node moves to `fake2`, the retry binds the failed run's inputs and worktree, and the parent hears only the
/// retry's failure.
async fn assert_failover_to_next_member(error: &ErrorEventRun) -> anyhow::Result<()> {
  let stack = &error.stack;
  let pool = Arc::clone(&stack.pool);
  assert_eq!(error.outcome, RunOutcomeKind::Failed);
  let retry = wait_for_retry(stack, &error.worker_id, &error.failed.id).await?;
  assert!(retry.is_some(), "the temporary error fails the run over to the next member");
  let retry = retry.expect("checked above");
  assert_eq!(stack.wait_terminal(&error.worker_id, &retry.id).await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(stack.child_reports(&error.manager_id)?.len() == 1)).await?;

  let first = error.first_backend.as_str();
  assert!(cooled_until(&pool, first)?.is_some(), "the failed member cools");
  assert!(cooled_until(&pool, "fake2")?.is_none(), "the next member stays selectable");
  let remaining = cooled_until(&pool, first)?.expect("checked above") - OffsetDateTime::now_utc();
  assert!(remaining > TimeDuration::minutes(29) && remaining <= DEFAULT_COOLDOWN, "{remaining:?}");
  assert_eq!(retry.backend.as_deref(), Some("fake2"));
  assert_eq!(retry.input_event_ids, error.failed.input_event_ids);
  assert_eq!(retry.worktree_path, error.failed.worktree_path);
  let switches = quota_failover_events(stack, &error.worker_id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"].as_str(), Some(first));
  assert_eq!(switches[0]["to"], "fake2");
  assert_eq!(
    switches[0]["recovers_at"].as_str(),
    bucket(&pool, first)?.map(|entry| format_minutes(entry.out_until)).as_deref()
  );
  let reports = stack.child_reports(&error.manager_id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(reports[0]["result_refs"], json!([format!("run:{}", retry.id)]));
  let pool_id = switches[0][event_types::QUOTA_FAILOVER_SET].as_str().unwrap_or_default();
  assert_eq!(
    member_ids(&stack.cfg, pool_id),
    ["fake", "fake2"],
    "the switch names a pool of both members"
  );
  settle_node(stack, &error.worker_id).await?;
  settle_node(stack, &error.manager_id).await
}

/// The no-failover case: no retry starts, and the parent hears the first run's failure once.
async fn assert_no_failover(error: &ErrorEventRun) -> anyhow::Result<()> {
  let stack = &error.stack;
  assert_eq!(error.outcome, RunOutcomeKind::Failed);
  settle_until(|| Ok(stack.child_reports(&error.manager_id)?.len() == 1)).await?;
  assert_eq!(stack.run_records(&error.worker_id)?.len(), 1, "no retry run starts");
  assert!(
    quota_failover_events(stack, &error.worker_id)?.is_empty(),
    "no failover event is written"
  );
  let reports = stack.child_reports(&error.manager_id)?;
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(reports[0]["result_refs"], json!([format!("run:{}", error.failed.id)]));
  settle_node(stack, &error.manager_id).await
}

/// No pool member cooled: the run's failure was neither a spent quota nor a temporary failure.
fn assert_no_member_cooled(error: &ErrorEventRun) -> anyhow::Result<()> {
  let pool = Arc::clone(&error.stack.pool);
  assert!(
    error
      .stack
      .cfg
      .backends
      .pool(ROTATION_POOL_ID)
      .expect("the rotation pool")
      .members
      .iter()
      .all(|member| cooled_until(&pool, &member.backend).unwrap().is_none()),
    "no member cools"
  );
  Ok(())
}

/// The worker whose backend the delegation named: no pool serves it, and it has no route.
async fn assert_named_worker(error: &ErrorEventRun) -> anyhow::Result<()> {
  let meta = error.stack.store().load_task_meta(&error.worker_id).await?;
  assert_eq!(meta.backend, "fake");
  assert!(meta.extra("route").is_none_or(Value::is_null), "a named worker has no route");
  assert_eq!(error.first_backend, "fake");
  Ok(())
}

/// The named backend's member recorded out: a spent quota or a temporary failure records every run's member out,
/// whether a pool chose it or the request named it.
fn assert_named_member_recorded_out(error: &ErrorEventRun) -> anyhow::Result<()> {
  let pool = Arc::clone(&error.stack.pool);
  assert!(
    cooled_until(&pool, &error.first_backend)?.is_some(),
    "the named backend '{}' is recorded out",
    error.first_backend
  );
  Ok(())
}

/// Acceptance A2: a named single-model child holds the A1 contract. Its one failed report names the model and the recovery
/// line that the model's ledger entry states, the same line the summary builder writes for a routed child.
async fn assert_named_single_model_report(error: &ErrorEventRun) -> anyhow::Result<()> {
  let entry =
    bucket(&error.stack.pool, &error.first_backend)?.expect("the named model is recorded out");
  let line =
    format!("{}, recovers at {}", entry.reason.event_reason(), format_minutes(entry.out_until));
  assert_single_model_failure(
    &error.stack,
    &error.manager_id,
    &error.worker_id,
    "run-initial",
    &error.first_backend,
    &line,
  )
  .await
}

/// The run's events log holds one `event_type` event for each launch: the first run and each same-backend rerun.
fn assert_launches_logged(error: &ErrorEventRun, event_type: &str) -> anyhow::Result<()> {
  let path = error
    .stack
    .store()
    .run_dir(&error.worker_id, &error.failed.id)
    .join(run_records::RUN_EVENTS_NAME);
  let logged = std::fs::read_to_string(path)?
    .lines()
    .map(serde_json::from_str::<Value>)
    .collect::<Result<Vec<_>, _>>()?;
  let launches = logged.iter().filter(|event| event["type"] == event_type).count();
  assert_eq!(launches, 1 + TEMPORARY_RERUNS, "{logged:?}");
  Ok(())
}

/// The run's events log holds the `result` event that the test scripted.
fn assert_result_logged(error: &ErrorEventRun, result: &str) -> anyhow::Result<()> {
  let path = error
    .stack
    .store()
    .run_dir(&error.worker_id, &error.failed.id)
    .join(run_records::RUN_EVENTS_NAME);
  let logged = std::fs::read_to_string(path)?
    .lines()
    .map(serde_json::from_str::<Value>)
    .collect::<Result<Vec<_>, _>>()?;
  assert!(
    logged.iter().any(|event| event["type"] == event_types::RESULT && event["result"] == result),
    "{logged:?}"
  );
  Ok(())
}

// A capacity error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn at_capacity_error_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let error = launch_error_event_worker(&[error_event(CAPACITY_MESSAGE, "")], true).await?;
  assert_failover_to_next_member(&error).await
}

// A run with no output fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn no_output_stall_error_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let error =
    launch_error_event_worker(&[error_event("model produced no output for 1200s", "")], true)
      .await?;
  assert_failover_to_next_member(&error).await
}

// A bad gateway error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn bad_gateway_error_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let message = "litellm.BadGatewayError: BadGatewayError: OpenAIException - Bad Gateway";
  let error = launch_error_event_worker(&[error_event(message, "")], true).await?;
  assert_failover_to_next_member(&error).await
}

// A connection error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn internal_server_error_with_connection_error_fails_over_on_the_worker_path()
-> anyhow::Result<()> {
  let message =
    "litellm.InternalServerError: InternalServerError: OpenAIException - Connection error.";
  let error = launch_error_event_worker(&[error_event(message, "")], true).await?;
  assert_failover_to_next_member(&error).await
}

// A 500 error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn internal_server_error_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let error = launch_error_event_worker(&[error_event("Internal Server Error", "")], true).await?;
  assert_failover_to_next_member(&error).await
}

// A closed peer fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn opencode_closed_peer_error_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let message = "OpenCode backend failed: peer closed connection without sending complete message body \
    (incomplete chunked read)";
  let error = launch_error_event_worker(&[error_event(message, "")], true).await?;
  assert_failover_to_next_member(&error).await
}

// A stderr tail and request id do not trigger failover: the step case.
#[tokio::test]
#[ignore = "integration"]
async fn step_limit_error_with_bad_gateway_content_does_not_fail_over() -> anyhow::Result<()> {
  let error = launch_error_event_worker(
    &[error_event("Step limit (1000) exceeded without task completion.", "Bad Gateway")],
    true,
  )
  .await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

// A stderr tail and request id do not trigger failover: the 400 case.
#[tokio::test]
#[ignore = "integration"]
async fn request_id_with_status_digits_does_not_fail_over() -> anyhow::Result<()> {
  let error = launch_error_event_worker(
    &[error_event("Error code: 400 - invalid request (request id req_502ab1)", "")],
    true,
  )
  .await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

// The review run's model-access refusal: the member cools with the refusal reason, and the run continues on the next
// member with the same input and a note that names the refusal.
#[tokio::test]
#[ignore = "integration"]
async fn an_access_refused_run_fails_over_to_the_next_member() -> anyhow::Result<()> {
  let refused = "Failed to authenticate. API Error: 401 Not allowed to access model due to tags configuration. \
                 Passed model=deepseek-flash and tags=['deepseek']";
  let error = launch_error_event_worker(&[claude_error_result(json!(401), refused)], true).await?;
  let stack = &error.stack;
  assert_eq!(error.outcome, RunOutcomeKind::Failed);
  let retry = wait_for_retry(stack, &error.worker_id, &error.failed.id)
    .await?
    .context("the refusal fails the run over to the next member")?;
  assert_eq!(stack.wait_terminal(&error.worker_id, &retry.id).await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(stack.child_reports(&error.manager_id)?.len() == 1)).await?;

  let first = error.first_backend.as_str();
  let pool = Arc::clone(&stack.pool);
  let row = bucket(&pool, first)?.context("the refused member is recorded out")?;
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED);
  let remaining = row.out_until.into_inner() - OffsetDateTime::now_utc();
  assert!(remaining > TimeDuration::minutes(29) && remaining <= DEFAULT_COOLDOWN, "{remaining:?}");
  assert_eq!(retry.backend.as_deref(), Some("fake2"), "the next member runs the retry");
  assert_eq!(
    retry.input_event_ids, error.failed.input_event_ids,
    "the retry reuses the failed run's input"
  );
  let switches = quota_failover_events(stack, &error.worker_id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["reason"], event_types::QUOTA_REASON_ACCESS_REFUSED);
  assert_eq!(switches[0]["from"].as_str(), Some(first));
  assert_eq!(switches[0]["to"], "fake2");
  let launch = std::fs::read_to_string(
    stack.store().run_dir(&error.worker_id, &retry.id).join(LAUNCH_TEXT_FILENAME),
  )?;
  assert!(
    launch.contains(&format!(
      "this task switched from backend {first} to fake2 after {first} refused access"
    )),
    "{launch}"
  );
  settle_node(stack, &error.worker_id).await?;
  settle_node(stack, &error.manager_id).await?;
  // Only the retry's own failure can end the task: the refusal left it open for the retry.
  let closes = stack
    .run_events(&error.worker_id)?
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::TASK_CLOSED)
    .collect::<Vec<_>>();
  for event in &closes {
    assert_eq!(
      event["run_ids"],
      json!([retry.id.clone()]),
      "the refusal itself did not end the task: {event}"
    );
  }
  Ok(())
}

// ---------------------------------------------------------------------------
// A launch refused by the Claude login layer
// ---------------------------------------------------------------------------

/// The recovery time the refused launch of these tests states.
const REFUSED_RECOVERY: &str = "2999-01-02T03:04:05Z";

/// A backend type whose every launch refuses, as the Claude login layer does when no login is usable.
struct RefusedLaunchLifecycle {
  failure: charliebot_services::backend::MemberFailure,
  resets_at: Option<UtcDateTime>,
}

impl charliebot_services::backend::BackendLifecycle for RefusedLaunchLifecycle {
  fn place<'a>(
    &'a self,
    _ctx: &'a charliebot_services::backend::LaunchContext,
  ) -> futures_util::future::BoxFuture<
    'a,
    anyhow::Result<
      charliebot_services::backend::Launch,
      charliebot_services::backend::LaunchRefused,
    >,
  > {
    Box::pin(async move {
      Err(charliebot_services::backend::LaunchRefused {
        message: "Claude account pool has no available account (main: auth-failure cooldown until 10:15 UTC); this \
                  run did not complete."
          .to_string(),
        failure: self.failure,
        resets_at: self.resets_at,
      })
    })
  }
}

fn refused_traits() -> charliebot_services::backend::BackendTraits {
  charliebot_services::backend::BackendTraits {
    resume: charliebot_services::backend::ResumeStyle::CliFlag,
    restart_reattach: false,
    preassigned_session_id: false,
    family_prefix: None,
    manual_compact: false,
    compact_hint: None,
    resume_reloads_instructions: true,
    worker_resume_reloads_instructions: false,
    review_image_reads: charliebot_services::backend::ReviewImageReads::None,
  }
}

/// Register the refusing types: an authentication failure with a stated recovery, a missing login recovering at once,
/// and a quota refusal with a stated reset.
fn register_refused_launch(
  registry: &mut RuntimeHooks,
) -> Result<(), charliebot_services::HookError> {
  let fixed = UtcDateTime::parse(REFUSED_RECOVERY).expect("the fixed recovery time parses");
  for (type_name, failure, resets_at) in [
    ("refused-launch", charliebot_services::backend::MemberFailure::AccessRefused, Some(fixed)),
    (
      "refused-missing-credentials",
      charliebot_services::backend::MemberFailure::AccessRefused,
      Some(UtcDateTime::now()),
    ),
    ("refused-quota", charliebot_services::backend::MemberFailure::Quota, Some(fixed)),
  ] {
    let lifecycle: Arc<dyn charliebot_services::backend::BackendLifecycle> =
      Arc::new(RefusedLaunchLifecycle { failure, resets_at });
    registry.backend_type(scripted_type(type_name, refused_traits(), Some(lifecycle)))?;
  }
  Ok(())
}

/// The option of one of the refusing types.
fn refused_option(id: &str) -> BackendOption {
  BackendOption {
    id: id.to_string(),
    label: id.to_string(),
    model: format!("{id}-model"),
    prompt_overlay: None,
    billing: None,
    backend_type: id.to_string(),
    type_fields: Mapping::new(),
    visible: true,
  }
}

/// Drive one manager turn on `backend` to its refused end.
async fn refused_manager_turn(backend: &str) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_package(
    vec![refused_option(backend)],
    Vec::new(),
    ("test.refused_launch", register_refused_launch),
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "refused-manager".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Refused manager".to_string()),
        backend: Some(backend.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  stack.dispatch.admit_input(&manager.id, event_types::USER, "continue", "user", json!({})).await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&manager.id).await?)?;
  assert_eq!(stack.wait_terminal(&manager.id, &run).await?, RunOutcomeKind::Failed);
  // The turn's input now waits for the recovery, so the node does not settle.
  settle_until(|| Ok(stack.run_records(&manager.id)?.len() == 2)).await?;
  Ok(stack)
}

/// Drive one implement worker run on `backend` to its refused end. `queued` starts the run through the queued `call`, not
/// through `launch`. Returns the stack and the worker's manager.
async fn refused_worker_run(backend: &str, queued: bool) -> anyhow::Result<(Stack, String)> {
  let scripts = Scripts::new(vec![result_script("manager noted")]);
  let stack = Stack::start_with_package(
    vec![refused_option(backend), scripts.option(BACKEND_ID, BACKEND_TYPE)],
    Vec::new(),
    ("test.refused_launch", register_refused_launch),
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let root = tempfile::tempdir()?;
  let (repo, worktree) = (root.path().join("repo"), root.path().join("worktree"));
  std::fs::create_dir(&repo)?;
  std::fs::create_dir(&worktree)?;
  let task = TaskSpec {
    goal: "implement the requested change".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "refused-worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(task),
        name: None,
        backend: Some(backend.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let admitted = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "implement this input batch", "user", json!({}))
    .await?;
  let record = RunRecord {
    backend: Some(backend.to_string()),
    model: Some(format!("{backend}-model")),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    branch_name: Some("charliebot/task-test".to_string()),
    worktree_path: Some(worktree.display().to_string()),
    input_event_ids: vec![
      admitted["id"].as_str().expect("an admitted input has an id").to_string(),
    ],
    ..synthetic_run(&worker.id, "run-initial", RunKind::Work)
  };
  register_run(&stack, record, "implement the requested change").await?;
  if queued {
    stack.adapter.call(&worker.id, &[], Some("run-initial")).await?;
  } else {
    stack.adapter.launch(&worker.id, "run-initial")?;
  }
  assert_eq!(stack.wait_terminal(&worker.id, "run-initial").await?, RunOutcomeKind::Failed);
  settle_node(&stack, &worker.id).await?;
  settle_node(&stack, &manager.id).await?;
  Ok((stack, manager.id))
}

/// The refused single-model worker's one failed report names its model and the login recovery time.
fn assert_refused_report(stack: &Stack, manager: &str, model: &str) -> anyhow::Result<()> {
  let reports = stack.child_reports(manager)?;
  assert_eq!(reports.len(), 1, "the refused run is reported once: {reports:?}");
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains(&format!("pool '{model}' has no selectable member:"))
      && summary.contains("access_refused, recovers at 2999-01-02T03:04"),
    "{reports:?}"
  );
  Ok(())
}

/// A manager turn whose logins all failed authentication records the member as an access refusal that recovers at the
/// earliest login disable end, not the 30-minute quota cooldown.
#[tokio::test]
#[ignore = "integration"]
async fn a_manager_turn_refused_by_its_logins_records_the_earliest_login_recovery()
-> anyhow::Result<()> {
  let stack = refused_manager_turn("refused-launch").await?;
  let row = bucket(&stack.pool, "refused-launch")?.expect("the refused member is recorded");
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED);
  assert_eq!(row.out_until.to_str(), REFUSED_RECOVERY);
  Ok(())
}

/// A worker whose logins all failed authentication records the same access refusal and earliest recovery.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_refused_by_its_logins_records_the_earliest_login_recovery() -> anyhow::Result<()>
{
  let (stack, _) = refused_worker_run("refused-launch", false).await?;
  let row = bucket(&stack.pool, "refused-launch")?.expect("the refused member is recorded");
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED);
  assert_eq!(row.out_until.to_str(), REFUSED_RECOVERY);
  Ok(())
}

/// Acceptance A1(b): a single-model worker whose launch its logins refuse fails, and its parent receives the model and the
/// login recovery time. The run starts through `launch`.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_single_model_launch_reports_the_model_and_its_recovery_time()
-> anyhow::Result<()> {
  let (stack, manager) = refused_worker_run("refused-launch", false).await?;
  assert_refused_report(&stack, &manager, "refused-launch")
}

/// Acceptance A1(c): the same refusal on a run that starts through the queued `call` reports the same way.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_single_model_queued_launch_reports_the_model_and_its_recovery_time()
-> anyhow::Result<()> {
  let (stack, manager) = refused_worker_run("refused-launch", true).await?;
  assert_refused_report(&stack, &manager, "refused-launch")
}

/// Logins without credentials can recover as soon as credentials are written, so the recorded row expires at once.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_refused_for_missing_credentials_records_a_row_that_expires_at_once()
-> anyhow::Result<()> {
  let (stack, _) = refused_worker_run("refused-missing-credentials", false).await?;
  let row =
    recorded(&stack.pool, "refused-missing-credentials")?.expect("the refused member is recorded");
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED);
  let remaining = row.out_until.into_inner() - OffsetDateTime::now_utc();
  assert!(
    remaining < TimeDuration::minutes(1),
    "the row expires at once instead of after a cooldown: {remaining:?}"
  );
  Ok(())
}

/// Quota exhaustion of every login keeps the quota reason and its stated reset.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_refused_for_quota_records_the_quota_reason_and_reset() -> anyhow::Result<()> {
  let (stack, _) = refused_worker_run("refused-quota", false).await?;
  let row = bucket(&stack.pool, "refused-quota")?.expect("the refused member is recorded");
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(row.out_until.to_str(), REFUSED_RECOVERY);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn system_event_with_temporary_message_does_not_fail_over() -> anyhow::Result<()> {
  let event = json!({"type": event_types::SYSTEM, "message": CAPACITY_MESSAGE, "content": ""});
  let error = launch_error_event_worker(&[event], true).await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

/// A backend that the delegation named has no other member: a temporary failure reruns on it until the bound is spent,
/// then the run fails to the parent with no failover.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_named_backend_capacity_error_reports_failure_without_failover() -> anyhow::Result<()> {
  let error = launch_named_temporary_worker(&error_event(CAPACITY_MESSAGE, "")).await?;
  assert_launches_logged(&error, event_types::ERROR)?;
  assert_named_worker(&error).await?;
  assert_named_member_recorded_out(&error)?;
  assert_no_failover(&error).await?;
  assert_named_single_model_report(&error).await
}

// A 502 result error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_502_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let result =
    "API Error: 502 litellm.BadGatewayError: BadGatewayError: OpenAIException - Bad Gateway";
  let error = launch_error_event_worker(&[claude_error_result(json!(502), result)], true).await?;
  assert_result_logged(&error, result)?;
  assert_failover_to_next_member(&error).await
}

// A 529 result error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_529_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let result =
    r#"API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
  let error = launch_error_event_worker(&[claude_error_result(json!(529), result)], true).await?;
  assert_result_logged(&error, result)?;
  assert_failover_to_next_member(&error).await
}

// A 429 result error fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_429_fails_over_on_the_worker_path() -> anyhow::Result<()> {
  let result =
    "API Error: 429 litellm.RateLimitError: RateLimitError: OpenAIException - rate limit exceeded";
  let error = launch_error_event_worker(&[claude_error_result(json!(429), result)], true).await?;
  assert_result_logged(&error, result)?;
  assert_failover_to_next_member(&error).await
}

/// The line the aigw gateway returns through the Claude Code CLI when a key's balance is spent: an errored `result`
/// event with status 402. The failure-triage fixtures carry the same line from a real work run.
const AIGW_SPENT_QUOTA: &str =
  "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance";

// A spent quota in an errored result fails over on a priority pool.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_spent_quota_fails_over_on_a_priority_pool() -> anyhow::Result<()> {
  let event = claude_error_result(json!(402), AIGW_SPENT_QUOTA);
  let error = launch_error_event_worker_on(&[event], ErrorEventPool::Priority).await?;
  assert_result_logged(&error, AIGW_SPENT_QUOTA)?;
  assert_failover_to_next_member(&error).await
}

// A spent quota in an errored result fails over on a rotate pool.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_spent_quota_fails_over_on_a_rotate_pool() -> anyhow::Result<()> {
  let error =
    launch_error_event_worker(&[claude_error_result(json!(402), AIGW_SPENT_QUOTA)], true).await?;
  assert_result_logged(&error, AIGW_SPENT_QUOTA)?;
  assert_failover_to_next_member(&error).await
}

// A spent quota on a named backend records that model out and ends the run with the quota error, without a switch.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_spent_quota_on_a_named_backend_ends_without_switching() -> anyhow::Result<()>
{
  let error =
    launch_error_event_worker(&[claude_error_result(json!(402), AIGW_SPENT_QUOTA)], false).await?;
  assert_result_logged(&error, AIGW_SPENT_QUOTA)?;
  assert_named_worker(&error).await?;
  assert_named_member_recorded_out(&error)?;
  let row =
    bucket(&Arc::clone(&error.stack.pool), "fake")?.expect("the named model is recorded out");
  assert_eq!(row.reason.event_reason(), charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(row.detail, AIGW_SPENT_QUOTA, "the record keeps the quota error");
  assert_no_failover(&error).await?;
  assert_named_single_model_report(&error).await
}

// A request error whose request id carries 429 digits is not a spent quota: it fails fast and cools no member.
#[tokio::test]
#[ignore = "integration"]
async fn request_error_result_with_429_in_its_request_id_does_not_fail_over() -> anyhow::Result<()>
{
  let result = "API Error: 400 litellm.BadRequestError: OpenAIException - invalid request \
    (request_id: 0b429c7d-1e2f-4a5b-8c9d-0e1f2a3b4c5d)";
  let error = launch_error_event_worker(&[claude_error_result(json!(400), result)], true).await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

// A result error with no status fails over on the worker path.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_without_status_connection_error_fails_over_on_the_worker_path()
-> anyhow::Result<()> {
  let result = "API Error: Connection error.";
  let error = launch_error_event_worker(&[claude_error_result(Value::Null, result)], true).await?;
  assert_result_logged(&error, result)?;
  assert_failover_to_next_member(&error).await
}

// Bad request result errors do not fail over: the reasoning case.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_400_reasoning_error_does_not_fail_over() -> anyhow::Result<()> {
  let result = "API Error: 400 litellm.BadRequestError: OpenAIException - The `reasoning_content` in the thinking mode \
    must be passed back to the API. (request_id: f69ad0ec-cd32-4570-917d-7689ec630120)";
  let error = launch_error_event_worker(&[claude_error_result(json!(400), result)], true).await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

// Bad request result errors do not fail over: the bad gateway case.
#[tokio::test]
#[ignore = "integration"]
async fn claude_result_400_mentioning_bad_gateway_does_not_fail_over() -> anyhow::Result<()> {
  let result = "API Error: 400 litellm.BadRequestError: upstream reported Bad Gateway";
  let error = launch_error_event_worker(&[claude_error_result(json!(400), result)], true).await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

#[tokio::test]
#[ignore = "integration"]
async fn non_error_claude_result_with_temporary_message_does_not_fail_over() -> anyhow::Result<()> {
  let event = json!({
    "type": event_types::RESULT,
    "is_error": false,
    "subtype": "error",
    "api_error_status": null,
    "result": "Fixed the Bad Gateway handler.",
  });
  let error = launch_error_event_worker(&[event], true).await?;
  assert_no_member_cooled(&error)?;
  assert_no_failover(&error).await
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_named_backend_claude_result_error_reports_failure_without_failover() -> anyhow::Result<()>
{
  let result =
    "API Error: 502 litellm.BadGatewayError: BadGatewayError: OpenAIException - Bad Gateway";
  let event = claude_error_result(json!(502), result);
  let error = launch_named_temporary_worker(&event).await?;
  assert_launches_logged(&error, event_types::RESULT)?;
  assert_named_worker(&error).await?;
  assert_named_member_recorded_out(&error)?;
  assert_no_failover(&error).await
}

/// A Claude Code synthetic API-error assistant event before `result` (`is_error: true`) is not real output: a named
/// worker retries on the same backend and completes without surfacing an error.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_named_backend_synthetic_api_error_retries_and_completes() -> anyhow::Result<()> {
  let message = "API Error: litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is currently unavailable.";
  let synthetic_error_assistant = json!({
    "type": event_types::ASSISTANT,
    "message": {"model": "<synthetic>", "content": [{"type": "text", "text": message}]},
    "is_api_error_message": true,
  });
  let first =
    events_script(&[synthetic_error_assistant, claude_error_result(Value::Null, message)], 1);
  let second = result_script("completed on retry");
  let error = launch_scripted_worker(&[first, second], ErrorEventPool::Named).await?;
  assert_eq!(error.outcome, RunOutcomeKind::Success);
  let path = error
    .stack
    .store()
    .run_dir(&error.worker_id, &error.failed.id)
    .join(run_records::RUN_EVENTS_NAME);
  let logged = std::fs::read_to_string(path)?
    .lines()
    .map(serde_json::from_str::<Value>)
    .collect::<Result<Vec<_>, _>>()?;
  let notices = logged
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .count();
  assert_eq!(notices, 1, "one retry notice marks the same-backend rerun: {logged:?}");
  Ok(())
}

/// An attempt that already produced real assistant text before a temporary failure is NOT retried: the worker fails on
/// its first launch so the reply is never repeated.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_named_backend_temporary_failure_after_output_does_not_retry() -> anyhow::Result<()> {
  let message = "API Error: litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is currently unavailable.";
  let assistant_output = json!({
    "type": event_types::ASSISTANT,
    "message": {"model": "fake-model", "content": [{"type": "text", "text": "already replied"}]},
  });
  let first = events_script(&[assistant_output, claude_error_result(Value::Null, message)], 1);
  let error = launch_scripted_worker(&[first], ErrorEventPool::Named).await?;
  let path = error
    .stack
    .store()
    .run_dir(&error.worker_id, &error.failed.id)
    .join(run_records::RUN_EVENTS_NAME);
  let logged = std::fs::read_to_string(path)?
    .lines()
    .map(serde_json::from_str::<Value>)
    .collect::<Result<Vec<_>, _>>()?;
  let result_count = logged.iter().filter(|event| event["type"] == event_types::RESULT).count();
  assert_eq!(result_count, 1, "an attempt that already produced output must not rerun: {logged:?}");
  assert_no_failover(&error).await
}

/// A stack over the option ids `ids`, each taking the scripts in launch order, with `pool` as the rotation. The
/// operator's access key is on disk, so the delegation route authorizes the call.
async fn cold_read_stack(scripts: &Scripts, ids: &[&str], pool: &[&str]) -> anyhow::Result<Stack> {
  let options = ids.iter().map(|id| scripts.option(id, BACKEND_TYPE)).collect();
  let stack = Stack::start_with(options, pool.iter().map(|id| id.to_string()).collect()).await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// A script that prints one `error` event carrying `message`, then exits with `code`: a failed attempt's evidence.
fn error_script(message: &str, code: i32) -> String {
  format!(
    "printf '%s\\n' '{}'; exit {code}",
    json!({"type": "error", "message": message, "content": message})
  )
}

/// A script that prints one successful result event carrying `text`. The shell argument is single-quoted, so its
/// single quotes are escaped.
fn answer_script(text: &str) -> String {
  let event = json!({"type": "result", "subtype": "success", "result": text}).to_string();
  format!("printf '%s\\n' '{}'", event.replace('\'', r"'\''"))
}

/// A cold-read answer that answers all eight questions with no re-read point, so the gate reads it and passes the page.
const READABLE_COLD_READ: &str = "(1) answered.\n(2) confirmed.\n(3) none\n(4) none\n(5) none\n(6) Yes.\n(7) CODES: none\n(8) none";

/// Delegate one cold read of `page` under `manager_id`. Returns the child's session id and its first run's id.
async fn delegate_cold_read(
  stack: &Stack,
  manager_id: &str,
  page: &Path,
) -> anyhow::Result<(String, String)> {
  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), cold_read_body(manager_id, page)).await?;
  anyhow::ensure!(status == StatusCode::OK, "{response}");
  Ok((text(&response, "session_id")?, text(&response, "run_id")?))
}

/// A string field of a response body.
fn text(body: &Value, key: &str) -> anyhow::Result<String> {
  Ok(
    body[key]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the body names no {key}: {body}"))?
      .to_string(),
  )
}

/// The backends of a node's work runs, in run order.
fn work_backends(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<String>> {
  let runs = stack.run_records(session_id)?;
  Ok(
    runs
      .into_iter()
      .filter(|run| run.kind == RunKind::Work)
      .filter_map(|run| run.backend)
      .collect(),
  )
}

/// The charlie-bot checkout, whose `prompts/` the cold-read run reads.
fn repo_checkout() -> anyhow::Result<&'static Path> {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .ok_or_else(|| anyhow::anyhow!("no repository root"))
}

/// The run's managed instructions hold the cold-reader system prompt alone, and its input is the page with the seven
/// questions.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_run_instructions_hold_only_the_system_prompt_and_the_input_is_the_page_and_questions()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![answer_script(READABLE_COLD_READ)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  // The page sits in the manager's session directory, which is the session that holds its reads.
  let artifacts = stack.cfg.charliebot_home.join("sessions").join(&manager.id).join("artifacts");
  std::fs::create_dir_all(&artifacts)?;
  let page = write_sitrep(&artifacts)?;
  let (child_id, run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  assert_eq!(stack.wait_terminal(&child_id, &run_id).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let run_dir = stack.store().run_dir(&child_id, &run_id);
  let snapshot: Value = serde_json::from_slice(&std::fs::read(run_dir.join(SNAPSHOT_FILENAME))?)?;
  let checkout = RepoRoot::new(Some(repo_checkout()?.as_os_str().to_os_string()))?;
  let (system_prompt, questions) = cold_read::load_texts(&checkout)?;
  let block_texts = snapshot["blocks"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|block| block["text"].as_str())
    .collect::<Vec<_>>();
  assert_eq!(block_texts, [system_prompt.as_str()]);
  let launch_text = std::fs::read_to_string(run_dir.join(LAUNCH_TEXT_FILENAME))?;
  let page_text = std::fs::read_to_string(&page)?;
  // The stack's taste hooks judge no library id, so the page's SHORTHAND RULE block names none in its CHECKED line.
  let checkout = RepoRoot::new(Some(repo_checkout()?.as_os_str().to_os_string()))?;
  let rule = cold_read_shorthand::rule_block(&checkout, &std::collections::BTreeSet::new())?;
  let vocabulary = reader_vocabulary::load(&checkout, None, &[])?.opening_block;
  assert_eq!(
    launch_text,
    cold_read::probe_input(&page_text, &vocabulary, &rule, &questions, "where are we?").unwrap()
  );
  // The completed read is recorded as one page read in the manager's session, with the codes its CODES line lists.
  let page_reads: Vec<Value> = stack
    .store()
    .chat_facts_of_types_sync(&manager.id, &[event_types::COLD_READ_CHECK])?
    .iter()
    .map(|event| event.to_value())
    .collect();
  assert_eq!(page_reads.len(), 1, "{page_reads:?}");
  assert_eq!(page_reads[0]["name"].as_str(), Some(cold_read::PAGE));
  assert_eq!(page_reads[0]["page"].as_str(), Some(page.display().to_string().as_str()));
  assert_eq!(page_reads[0]["findings"], json!([]));
  let builds = scripts.builds();
  let prompt = builds[0].prompt.lock().expect("prompt mutex is not poisoned").clone();
  assert_eq!(prompt.as_deref(), Some(launch_text.as_str()));
  Ok(())
}

/// A first reader that fails and a second that answers. The report states the page, the failed attempt, the answering
/// backend and its answer, and the child completes.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_success_report_carries_attempts_backend_and_answers() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let answers = "(1) The reader's problem.\n(2) confirmed.\n(3) third.\n(4) fourth.\n(5) none\n(6) sixth.\n(7) CODES: none\n(8) eighth.";
  let scripts = Scripts::new(vec![error_script("alpha exploded", 1), answer_script(answers)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (child_id, _run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let digest = charliebot_core::text_repr::sha256_hex(&std::fs::read_to_string(&page)?);
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  let summary = text(&report, "summary")?;
  assert!(
    summary.starts_with(&format!(
      "cold read of {}\npage sha256 {digest}\nattempt alpha failed: alpha exploded\nbackend beta\nre-read points: 0\n\
       {answers}",
      page.display()
    )),
    "{summary}"
  );
  assert!(
    summary.contains(&format!("charliebot session conclusion --session {child_id} --run")),
    "{summary}"
  );
  assert_eq!(stack.store().task_state(&child_id)?, "completed");
  // The retry took the next pool backend past the tried one.
  assert_eq!(work_backends(&stack, &child_id)?, ["alpha", "beta"]);
  Ok(())
}

/// A reader that lists five re-read points does not fail the cold read. The child completes, and its report carries the
/// count with its points and no FAIL line.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_report_counts_five_re_read_points_and_carries_no_fail_line() -> anyhow::Result<()>
{
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let answers = "(1) The reader's problem.\n(2) confirmed.\n(3) third.\n(4) fourth.\n(5) - first point\n- second point\n- third point\n- fourth point\n- fifth point\n(6) sixth.\n(7) CODES: none\n(8) eighth.";
  let scripts = Scripts::new(vec![answer_script(answers)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  let summary = text(&report, "summary")?;
  assert!(summary.contains("\nre-read points: 5\n"), "{summary}");
  assert!(!summary.contains("FAIL"), "{summary}");
  Ok(())
}

/// A reader that exits with an empty answer is a failed attempt, and the next backend answers.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_empty_answer_counts_as_a_failed_run() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![answer_script(""), answer_script(READABLE_COLD_READ)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  let summary = text(&report, "summary")?;
  let lines = summary.lines().collect::<Vec<_>>();
  assert!(lines.contains(&"attempt alpha failed: empty final answer"), "{summary}");
  assert!(lines.contains(&"backend beta"), "{summary}");
  Ok(())
}

/// A reader whose question 5 is prose is a reader fault: its run is a failed attempt that names the fault, the next
/// backend reads the page, and the report carries no FAIL line.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_reader_fault_is_a_failed_attempt_and_the_next_backend_answers()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let fault = "(1) The reader's problem.\n(2) confirmed.\n(3) third.\n(4) fourth.\n(5) The page used two terms I had to look up.\n(6) sixth.\n(7) CODES: none\n(8) eighth.";
  let readable = "(1) The reader's problem.\n(2) confirmed.\n(3) third.\n(4) fourth.\n(5) none\n(6) sixth.\n(7) CODES: none\n(8) eighth.";
  let scripts = Scripts::new(vec![answer_script(fault), answer_script(readable)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (child_id, _run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  let summary = text(&report, "summary")?;
  let lines = summary.lines().collect::<Vec<_>>();
  assert!(
    lines.contains(
      &"attempt alpha failed: reader fault: answer 5 is not a list: The page used two terms I had to look up."
    ),
    "{summary}"
  );
  assert!(lines.contains(&"backend beta"), "{summary}");
  assert!(lines.contains(&"re-read points: 0"), "{summary}");
  assert!(!summary.contains("FAIL"), "{summary}");
  assert_eq!(work_backends(&stack, &child_id)?, ["alpha", "beta"]);
  Ok(())
}

/// INC-641 and INC-651: a reader fault, a retry that answered, and then a boot pass over the closed child. The replay
/// of the faulted attempt must not register a further retry. The pool has a third member, so a retry would be selected
/// and its launch on the completed child would be withheld.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_boot_replay_after_the_retry_answered_registers_no_further_retry()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let fault = "(1) The reader's problem.\n(2) confirmed.\n(3) third.\n(4) fourth.\n(5) The page used two terms I had to look up.\n(6) sixth.\n(7) CODES: none\n(8) eighth.";
  let scripts = Scripts::new(vec![answer_script(fault), answer_script(READABLE_COLD_READ)]);
  let stack =
    cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta", "gamma"], &["alpha", "beta", "gamma"])
      .await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (child_id, _run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  assert_eq!(stack.store().task_state(&child_id)?, "completed");
  assert_eq!(work_backends(&stack, &child_id)?, ["alpha", "beta"]);

  stack.boot().await?;
  assert_eq!(
    work_backends(&stack, &child_id)?,
    ["alpha", "beta"],
    "the replay registers no retry for a completed child"
  );
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  Ok(())
}

/// The retry passes the failed run's backend as tried, so the selection skips it and the next pool member takes the
/// work. There is no spy on the selection's tried list. Here the selection is called with the same lists, and the
/// retry's run is checked.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_retry_selects_the_next_backend_with_the_tried_list() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts =
    Scripts::new(vec![error_script("alpha exploded", 1), answer_script(READABLE_COLD_READ)]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (child_id, _run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  assert_eq!(work_backends(&stack, &child_id)?, ["alpha", "beta"]);

  // The delegation resolves the first backend with an empty tried list; the retry passes ["alpha"].
  let cfg = stack.features.config.get()?;
  let pool = Arc::clone(&stack.pool);
  let first = spawner_backends::select_verify_backend(
    &cfg,
    stack.store(),
    &manager.id,
    CallClass::ColdRead,
    &[],
    &pool,
    false,
  )
  .await?;
  assert_eq!(
    first.map(|(backend, _, tried)| (backend, tried)),
    Some(("alpha".to_string(), vec!["alpha".to_string()]))
  );
  let retry = spawner_backends::select_verify_backend(
    &cfg,
    stack.store(),
    &manager.id,
    CallClass::ColdRead,
    &["alpha".to_string()],
    &pool,
    false,
  )
  .await?;
  assert_eq!(
    retry.map(|(backend, _, tried)| (backend, tried)),
    Some(("beta".to_string(), vec!["alpha".to_string(), "beta".to_string()]))
  );
  Ok(())
}

/// Every reader fails, so the report names each attempt and the trailer, and its delivery archives the child once.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_every_backend_failed_reports_and_the_child_is_archived() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![
    error_script("alpha exploded", 1),
    error_script("beta exploded", 1),
    error_script("fake exploded", 1),
  ]);
  let stack = cold_read_stack(&scripts, &[BACKEND_ID, "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (child_id, _run_id) = delegate_cold_read(&stack, &manager.id, &page).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let digest = charliebot_core::text_repr::sha256_hex(&std::fs::read_to_string(&page)?);
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "failed");
  assert_eq!(
    report["summary"],
    format!(
      "cold read of {}\npage sha256 {digest}\nattempt alpha failed: alpha exploded\n\
       attempt beta failed: beta exploded\nattempt fake failed: fake exploded\nevery model failed (3 tried)",
      page.display()
    )
  );
  // The all-failed report's delivery archived the stopped child.
  settle_until(|| Ok(stack.store().task_state(&child_id)? == "archived")).await?;
  let closes = stack.closes(&child_id)?;
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "archived");
  assert_eq!(closes[0]["actor"], "system");
  Ok(())
}

// ---------------------------------------------------------------------------
// Devin rate-limit retries
// ---------------------------------------------------------------------------

/// The fake `devin` CLI: its print mode and its ACP server both answer from the staged responses.
const FAKE_DEVIN: &str = include_str!("../../../backends/all/tests/fixtures/fake_devin.sh");
/// The recorded incident: devin's `cognition.ai/retryable` rate-limit rejection with a 22-second reset, as the ACP
/// session/prompt error object carries it.
const DEVIN_INCIDENT: &str = r#"{"code":-32000,"message":"Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 22 seconds.","data":{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}"#;
/// The rejection of a daily quota reset 15 hours and 42 minutes after `now`, stated to the minute as devin states it, and
/// the reset the run must record. The reset is built from the clock: the parser reads the year nearest the rejection's
/// own clock, so a fixed date would read as elapsed once it has passed.
fn daily_reset_error(now: OffsetDateTime) -> anyhow::Result<(String, OffsetDateTime)> {
  const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
  let reset = (now + TimeDuration::hours(15) + TimeDuration::minutes(42))
    .replace_second(0)?
    .replace_nanosecond(0)?;
  let month = MONTHS[usize::from(u8::from(reset.month())) - 1];
  let error = format!(
    r#"{{"code":-32000,"message":"Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 15 hours 42 minutes (at {month} {} {:02}:{:02} UTC).","data":{{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}}}"#,
    reset.day(),
    reset.hour(),
    reset.minute(),
  );
  Ok((error, reset))
}

thread_local! {
  /// The fake Devin host of the next `test.devin` registration. The test sets it just before registering, on the
  /// thread that registers.
  static DEVIN_HOST: RefCell<Option<CliHost>> = const { RefCell::new(None) };
}

fn register_test_devin(registry: &mut RuntimeHooks) -> Result<(), charliebot_services::HookError> {
  let host = DEVIN_HOST
    .with(|cell| cell.borrow_mut().take())
    .expect("the test sets the fake Devin host before registering");
  charliebot_backends::drivers::devin::register_with_host(registry, host)
}

/// The fake `devin` binary in `dir`, with its staged-response contract.
fn stage_fake_devin(dir: &Path) -> anyhow::Result<()> {
  std::fs::create_dir_all(dir)?;
  write_executable(&dir.join("devin"), FAKE_DEVIN);
  Ok(())
}

/// Stages `responses/<call>/` of the fake devin: its ACP error object (`error.json`, when `error` is not empty), its exit
/// code and, on `succeeded`, its answer.
fn stage_devin_response(
  dir: &Path,
  call: usize,
  error: &str,
  exit_code: i32,
  succeeded: bool,
) -> anyhow::Result<()> {
  let response = dir.join("responses").join(call.to_string());
  std::fs::create_dir_all(&response)?;
  if !error.is_empty() {
    std::fs::write(response.join("error.json"), error)?;
  }
  std::fs::write(response.join("exit_code"), exit_code.to_string())?;
  if succeeded {
    std::fs::write(response.join("answer.txt"), "The number is 41.\n")?;
  }
  Ok(())
}

/// The helper binary that supervises a final-stdout transport run in tests.
fn fake_program_bin() -> PathBuf {
  let exe = std::env::current_exe().expect("the test binary path");
  exe
    .ancestors()
    .skip(1)
    .map(|dir| dir.join("fake_program"))
    .find(|candidate| candidate.is_file())
    .expect(
      "cargo builds the fake-program helper into the target directory that holds the test binary",
    )
}

/// The `devin` backend option: its type names no fields.
fn devin_option() -> BackendOption {
  BackendOption {
    id: "devin".to_string(),
    label: "Devin".to_string(),
    model: "fake-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "devin".to_string(),
    type_fields: Mapping::new(),
    visible: true,
  }
}

/// An implement worker's first run over the staged fake devin, as `launch_error_event_worker` builds it over the
/// scripted type: a pool of `devin` and `fake2`, the manager node on `fake`, the staged calls the test lays down.
struct DevinErrorRun {
  stack: Stack,
  manager_id: String,
  worker_id: String,
  fake_bin: PathBuf,
  first: RunRecord,
  outcome: RunOutcomeKind,
  _root: tempfile::TempDir,
}

/// One staged devin call: the ACP error it answers its prompt with (empty for none), its exit code and, on `succeeded`,
/// its answer.
#[derive(Clone, Copy)]
struct StagedDevinCall<'a> {
  error: &'a str,
  exit_code: i32,
  succeeded: bool,
}

/// A staged call that answers with the recorded rate-limit incident and exits 1.
const DEVIN_RATE_LIMIT: StagedDevinCall<'static> =
  StagedDevinCall { error: DEVIN_INCIDENT, exit_code: 1, succeeded: false };
// Review preparation runs Git under a Tokio timeout. Keep real time for subprocesses and
// stage a short reset so even three retries fit inside the terminal wait.
fn short_reset_error() -> String {
  DEVIN_INCIDENT.replace("22 seconds", "1 second")
}

/// A staged call that ends in the answer.
const DEVIN_SUCCESS: StagedDevinCall<'static> =
  StagedDevinCall { error: "", exit_code: 0, succeeded: true };

/// Launch the devin-first pool's implement worker: `calls` stage the devin's responses in call order, and `scripts`
/// feed the scripted backends that take over after the devin run, in build order.
async fn launch_devin_error_worker(
  pool_chosen: bool,
  scripts: Vec<String>,
  calls: &[StagedDevinCall<'_>],
) -> anyhow::Result<DevinErrorRun> {
  launch_error_worker_on(devin_option(), pool_chosen, scripts, calls).await
}

/// [`launch_devin_error_worker`] over `devin` as the pool's devin option.
async fn launch_error_worker_on(
  devin: BackendOption,
  pool_chosen: bool,
  scripts: Vec<String>,
  calls: &[StagedDevinCall<'_>],
) -> anyhow::Result<DevinErrorRun> {
  let root = tempfile::tempdir()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  let numbered_calls = calls.iter().enumerate();
  for (index, call) in numbered_calls {
    stage_devin_response(&fake_bin, index + 1, call.error, call.exit_code, call.succeeded)?;
  }
  test_final_stdout::use_final_stdout_supervisor(fake_program_bin());
  DEVIN_HOST.with(|cell| {
    *cell.borrow_mut() =
      Some(CliHost { path: fake_bin.display().to_string(), home: root.path().join("fake-home") })
  });
  let scripts = Scripts::new(scripts);
  let options = vec![
    BackendOption { model: "fake-model".to_string(), ..scripts.option(BACKEND_ID, BACKEND_TYPE) },
    devin,
    BackendOption { model: "fake-model".to_string(), ..scripts.option("fake2", BACKEND_TYPE) },
  ];
  let stack = Stack::start_with_package(
    options,
    vec!["devin".to_string(), "fake2".to_string()],
    ("test.devin", register_test_devin),
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let (session_backend, first_backend) = if pool_chosen {
    let pool = Arc::clone(&stack.pool);
    let member = pool
      .selector(&stack.cfg)
      .select(ROTATION_POOL_ID, &SelectionContext::new(UtcDateTime::now()))?
      .choice
      .expect("the pool selects a first member")
      .option
      .id;
    (ROTATION_POOL_ID.to_string(), member)
  } else {
    ("devin".to_string(), "devin".to_string())
  };

  let (repo, _origin) = init_repo_with_origin(root.path())?;
  let branch = "charliebot/task-test";
  synthetic_git(&repo, &["checkout", "-b", branch])?;
  let worktree = root.path().join("worktree");
  std::fs::create_dir(&worktree)?;
  let task = TaskSpec {
    goal: "implement the requested change".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let worker = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "worker".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(task),
        name: None,
        backend: Some(session_backend.clone()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  if pool_chosen {
    stack
      .store()
      .update_slot_fields(
        &worker.id,
        model_pool::OWNER,
        Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(first_backend))]),
      )
      .await?;
  }
  let admitted = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "implement this input batch", "user", json!({}))
    .await?;
  // The mid-turn registry is process-wide and keyed by run id, and the tests of this binary share their stable ids,
  // so each launch names its first run with a fresh id.
  let run_id = format!("run-initial-{}", uuid::Uuid::new_v4());
  let record = RunRecord {
    backend: Some(first_backend),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.display().to_string()),
    input_event_ids: vec![
      admitted["id"].as_str().expect("an admitted input has an id").to_string(),
    ],
    ..synthetic_run(&worker.id, &run_id, RunKind::Work)
  };
  register_run(&stack, record, "implement the requested change").await?;
  stack.adapter.launch(&worker.id, &run_id)?;
  let outcome = stack.wait_terminal(&worker.id, &run_id).await?;
  let first = stack
    .run_records(&worker.id)?
    .into_iter()
    .find(|run| run.id == run_id)
    .expect("the first run is recorded");
  Ok(DevinErrorRun {
    stack,
    manager_id: manager.id,
    worker_id: worker.id,
    fake_bin,
    first,
    outcome,
    _root: root,
  })
}

/// The fake devin's call count after the run, read from `call-count`.
fn devin_call_count(fake_bin: &Path) -> anyhow::Result<String> {
  Ok(std::fs::read_to_string(fake_bin.join("call-count"))?.trim().to_string())
}

/// A worker whose devin run hits the stated rate limit with no other pool member waits it out on devin, and the retry's success
/// opens the review; nothing cools and nothing fails over.
#[tokio::test]
#[ignore = "integration"]
async fn a_devin_worker_retries_in_place_and_reaches_review() -> anyhow::Result<()> {
  // The review and the manager turn take the two scripts; the third staged call only covers a devin review pick.
  let scripts = vec![result_script("settled"), result_script("manager noted")];
  let error = short_reset_error();
  let limit = StagedDevinCall { error: &error, ..DEVIN_RATE_LIMIT };
  let calls = [limit, DEVIN_SUCCESS, DEVIN_SUCCESS];
  let run = launch_devin_error_worker(false, scripts, &calls).await?;

  assert_eq!(run.outcome, RunOutcomeKind::Success);
  assert_eq!(run.first.backend.as_deref(), Some("devin"));
  assert!(run.fake_bin.join("call-2-argv.txt").is_file(), "devin took a second call");
  let pool = Arc::clone(&run.stack.pool);
  // The stored record, since a wrong one-second hold would have expired during the retry wait.
  assert!(recorded(&pool, "devin")?.is_none(), "a retried reset does not cool the member");
  assert!(
    quota_failover_events(&run.stack, &run.worker_id)?.is_empty(),
    "no failover event is written"
  );
  assert_eq!(
    run.stack.run_ids_of_kind(&run.worker_id, RunKind::Work)?.len(),
    1,
    "no retry run starts"
  );
  settle_until(|| Ok(!run.stack.run_ids_of_kind(&run.worker_id, RunKind::Review)?.is_empty()))
    .await?;
  settle_node(&run.stack, &run.worker_id).await?;
  Ok(())
}

/// A pool-chosen worker does not wait out devin's stated reset: it cools devin at that reset after one call and fails
/// the run over to the pool's next member.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_chosen_devin_worker_cools_at_the_reset_and_fails_over_at_the_first_refusal()
-> anyhow::Result<()> {
  let retry_events = [
    json!({"type": event_types::ASSISTANT, "message": {"content": [{"type": "text", "text": "retry stopped"}]}}),
  ];
  let scripts = vec![events_script(&retry_events, 1), result_script("manager noted")];
  let run = launch_devin_error_worker(true, scripts, &[DEVIN_RATE_LIMIT]).await?;

  assert_eq!(run.outcome, RunOutcomeKind::Failed);
  assert_eq!(devin_call_count(&run.fake_bin)?, "1");
  let pool = Arc::clone(&run.stack.pool);
  let remaining = cooled_until(&pool, "devin")?.expect("devin cools at the reset its error stated")
    - OffsetDateTime::now_utc();
  assert!(
    remaining > TimeDuration::seconds(10) && remaining < TimeDuration::minutes(5),
    "{remaining}"
  );
  assert!(cooled_until(&pool, "fake2")?.is_none(), "the next member stays selectable");

  let retry = wait_for_retry(&run.stack, &run.worker_id, &run.first.id).await?;
  let retry = retry.expect("the refused run fails over to the next member");
  assert_eq!(retry.backend.as_deref(), Some("fake2"));
  assert_eq!(run.stack.wait_terminal(&run.worker_id, &retry.id).await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(run.stack.child_reports(&run.manager_id)?.len() == 1)).await?;
  let switches = quota_failover_events(&run.stack, &run.worker_id)?;
  assert_eq!(switches.len(), 1, "{switches:?}");
  assert_eq!(switches[0]["from"].as_str(), Some("devin"));
  assert_eq!(switches[0]["to"], "fake2");
  assert_eq!(
    switches[0]["recovers_at"].as_str(),
    bucket(&pool, "devin")?.map(|entry| format_minutes(entry.out_until)).as_deref()
  );
  settle_node(&run.stack, &run.worker_id).await
}

/// The worker records the absolute daily reset from Devin's quota rejection even when the retry wait exceeds the cap.
#[tokio::test]
#[ignore = "integration"]
async fn a_devin_worker_records_the_daily_reset_outside_the_automatic_wait_cap()
-> anyhow::Result<()> {
  let scripts = vec![result_script("settled"), result_script("manager noted")];
  let (error, reset) = daily_reset_error(OffsetDateTime::now_utc())?;
  let run = launch_devin_error_worker(
    true,
    scripts,
    &[StagedDevinCall { error: &error, exit_code: 1, succeeded: false }],
  )
  .await?;

  assert_eq!(run.first.backend.as_deref(), Some("devin"));
  assert_eq!(devin_call_count(&run.fake_bin)?, "1");
  let until = recorded_until(&Arc::clone(&run.stack.pool), "devin")?
    .expect("the daily quota rejection records Devin cooling");
  assert_eq!(UtcDateTime::from(until), UtcDateTime::from(reset));
  Ok(())
}

/// A manager turn records Devin's stated daily reset through its finish callback, without waiting for it.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_manager_turn_records_the_daily_reset_outside_the_automatic_wait_cap()
-> anyhow::Result<()> {
  let root = tempfile::tempdir()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  let (error, reset) = daily_reset_error(OffsetDateTime::now_utc())?;
  stage_devin_response(&fake_bin, 1, &error, 1, false)?;
  test_final_stdout::use_final_stdout_supervisor(fake_program_bin());
  DEVIN_HOST.with(|cell| {
    *cell.borrow_mut() =
      Some(CliHost { path: fake_bin.display().to_string(), home: root.path().join("fake-home") });
  });

  let scripts = Scripts::new(Vec::new());
  let stack = Stack::start_with_package(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE), devin_option()],
    Vec::new(),
    ("test.devin", register_test_devin),
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "manager-daily-reset".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: None,
        backend: Some("devin".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  stack.dispatch.admit_input(&manager.id, event_types::USER, "continue", "user", json!({})).await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&manager.id).await?)?;

  assert_eq!(stack.wait_terminal(&manager.id, &run).await?, RunOutcomeKind::Failed);
  assert_eq!(std::fs::read_to_string(fake_bin.join("call-count"))?.trim(), "1");
  let until = recorded_until(&stack.pool, "devin")?.expect("the manager records Devin cooling");
  assert_eq!(UtcDateTime::from(until), UtcDateTime::from(reset));
  Ok(())
}

/// A subscription devin option runs under a login, as a configured devin model does, and its driver names no login on the
/// run. The rate-limit rejection still holds the member out of the pool until the stated clock.
#[tokio::test]
#[ignore = "integration"]
async fn a_subscription_devin_rate_limit_keeps_the_member_out_until_the_stated_clock()
-> anyhow::Result<()> {
  // A clock with no date reads as today until its minute has passed, so the stated clock is hours ahead of the run. The
  // stated duration ends 30 minutes before it, so a reset read from the duration alone fails the clock assertion.
  let clock = OffsetDateTime::now_utc() + TimeDuration::hours(5);
  let rejection = format!(
    r#"{{"code":-32010,"message":"Reached free model rate limit. Please switch to a different model. Your limit will reset in 4 hours 30 minutes (at {:02}:{:02} UTC).","data":{{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}}}"#,
    clock.hour(),
    clock.minute(),
  );
  let devin = BackendOption { billing: Some(PoolBilling::Subscription), ..devin_option() };
  let scripts = vec![result_script("settled"), result_script("manager noted")];
  let run = launch_error_worker_on(
    devin,
    true,
    scripts,
    &[StagedDevinCall { error: &rejection, exit_code: 1, succeeded: false }],
  )
  .await?;
  assert_eq!(run.first.backend.as_deref(), Some("devin"));

  let selector = run.stack.pool.selector(&run.stack.cfg);
  let now = UtcDateTime::now();
  let until = selector
    .cooling_until("devin", &SelectionContext::new(now))?
    .expect("the rejection holds the devin member out");
  assert_eq!(
    (until.into_inner().hour(), until.into_inner().minute()),
    (clock.hour(), clock.minute())
  );
  let held = selector.member_state_reason("devin", &SelectionContext::new(now))?;
  assert!(held.starts_with("quota_error, recovers at "), "{held}");
  let next = selector
    .peek(ROTATION_POOL_ID, &SelectionContext::new(now))?
    .choice
    .expect("another member runs");
  assert_eq!(next.option.id, "fake2");
  settle_node(&run.stack, &run.worker_id).await
}

/// A worker pinned on devin records devin out and does not fail over: the exhausted run's report carries devin's exhausted
/// line with its recovery time, then the run's own error text.
#[tokio::test]
#[ignore = "integration"]
async fn a_pinned_devin_worker_exhausts_retries_records_it_out_and_reports_the_error()
-> anyhow::Result<()> {
  let scripts = vec![result_script("manager noted")];
  let error = short_reset_error();
  let limit = StagedDevinCall { error: &error, ..DEVIN_RATE_LIMIT };
  // The last refusal is not retried, so its full stated reset keeps the hold active for the assertion below.
  let run =
    launch_devin_error_worker(false, scripts, &[limit, limit, limit, DEVIN_RATE_LIMIT]).await?;

  assert_eq!(run.outcome, RunOutcomeKind::Failed);
  assert_eq!(devin_call_count(&run.fake_bin)?, "4");
  let pool = Arc::clone(&run.stack.pool);
  assert!(
    cooled_until(&pool, "devin")?.is_some(),
    "an explicitly pinned run records its backend out"
  );
  assert!(
    quota_failover_events(&run.stack, &run.worker_id)?.is_empty(),
    "no failover event is written"
  );
  assert_eq!(run.stack.run_records(&run.worker_id)?.len(), 1, "no retry run starts");
  settle_until(|| Ok(run.stack.child_reports(&run.manager_id)?.len() == 1)).await?;
  let reports = run.stack.child_reports(&run.manager_id)?;
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(reports[0]["result_refs"], json!([format!("run:{}", run.first.id)]));
  settle_node(&run.stack, &run.worker_id).await
}

thread_local! {
  static ROUTED_CLAUDE_STATE: RefCell<Option<Arc<ClaudeAccountState>>> = const { RefCell::new(None) };
}

/// A task worktree with source and an uncommitted file, and no build directory yet.
fn worktree_with_source(root: &Path) -> anyhow::Result<PathBuf> {
  let worktree = root.join("worktree");
  std::fs::create_dir_all(worktree.join("rust/src"))?;
  std::fs::write(worktree.join("rust/src/lib.rs"), "pub fn answer() -> u32 {\n  42\n}\n")?;
  std::fs::write(worktree.join("rust/uncommitted.txt"), "work in progress\n")?;
  Ok(worktree)
}

/// Add the build directory a run leaves under the worktree.
fn add_rust_target(worktree: &Path) -> anyhow::Result<()> {
  std::fs::create_dir_all(worktree.join("rust/target/debug"))?;
  std::fs::write(worktree.join("rust/target/debug/build.bin"), vec![0u8; 4096])?;
  Ok(())
}

/// One trigger of `session_id` in `status`, as the trigger writer stores it.
fn write_target_trigger(
  stack: &Stack,
  session_id: &str,
  status: TriggerStatus,
) -> anyhow::Result<()> {
  let fired_at = match status {
    TriggerStatus::Pending | TriggerStatus::Cancelled => None,
    TriggerStatus::Fired => Some(UtcDateTime::parse("2026-11-19T09:30:00Z")?),
  };
  let trigger = PendingTrigger {
    id: "target-trigger".to_string(),
    session_id: session_id.to_string(),
    fire_at: UtcDateTime::parse("2026-11-19T10:22:23Z")?,
    message: "target wake".to_string(),
    created_at: UtcDateTime::parse("2026-11-19T09:22:23Z")?,
    status,
    fired_at,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&stack.store().session_dir(session_id), &trigger)
}

/// The source and the uncommitted file that every removal must leave in place.
fn assert_source_survives(worktree: &Path) -> anyhow::Result<()> {
  assert_eq!(
    std::fs::read_to_string(worktree.join("rust/src/lib.rs"))?,
    "pub fn answer() -> u32 {\n  42\n}\n"
  );
  assert_eq!(std::fs::read_to_string(worktree.join("rust/uncommitted.txt"))?, "work in progress\n");
  Ok(())
}

fn worktree_run(session_id: &str, run_id: &str, kind: RunKind, worktree: &Path) -> RunRecord {
  RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    worktree_path: Some(worktree.display().to_string()),
    ..synthetic_run(session_id, run_id, kind)
  }
}

/// The record of `run_id` as the store holds it now.
fn recorded_run(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<RunRecord> {
  stack.store().read_run_sync(session_id, run_id)?.context("run is recorded")
}

#[tokio::test]
#[ignore = "integration"]
async fn a_work_run_end_keeps_the_target_while_its_review_is_queued() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-work-review", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;
  stack
    .register(RunRecord {
      review_of_run_id: Some("work".to_string()),
      ..worktree_run(&session.id, "review", RunKind::Review, &worktree)
    })
    .await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
    .await;

  assert!(worktree.join("rust/target").is_dir(), "a queued review keeps the build it reuses");
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_run_end_removes_the_target_when_no_other_run_is_live() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-review-end", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;
  stack
    .register(RunRecord {
      review_of_run_id: Some("work".to_string()),
      ..worktree_run(&session.id, "review", RunKind::Review, &worktree)
    })
    .await?;
  stack.record_terminal(&session.id, "review", RunOutcomeKind::Success).await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "review")?)
    .await;

  assert!(
    !worktree.join("rust/target").exists(),
    "the review's end leaves no live run to reuse the build"
  );
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pending_trigger_keeps_the_target_at_the_worker_run_end() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-pending-trigger", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  write_target_trigger(&stack, &session.id, TriggerStatus::Pending)?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
    .await;

  assert!(worktree.join("rust/target").is_dir(), "the trigger's wake reuses the build");
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pending_trigger_on_an_archived_task_leaves_the_target_removable() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session =
    stack.node("target-archived-pending-trigger", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  write_target_trigger(&stack, &session.id, TriggerStatus::Pending)?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;
  let archived = stack
    .completion
    .archive_subtree(
      &session.id,
      Some("archive-with-pending-trigger"),
      "close with the trigger still pending",
      &[],
      &[],
      &completion::ArchiveAuthority::Operator,
    )
    .await?;
  assert_eq!(archived, vec![session.id.clone()]);
  assert_eq!(stack.store().task_state(&session.id)?, "archived");
  let triggers =
    trigger_files::read_trigger_files(stack.store().session_dir(&session.id).join("triggers"))?;
  assert_eq!(triggers.len(), 1);
  assert_eq!(triggers[0].status, TriggerStatus::Pending, "the archive leaves the trigger behind");

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
    .await;

  assert!(
    !worktree.join("rust/target").exists(),
    "a closed task's leftover trigger cannot hold the build"
  );
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_fired_or_cancelled_trigger_leaves_the_target_removable() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let root = tempfile::tempdir()?;
  for (label, status) in [("fired", TriggerStatus::Fired), ("cancelled", TriggerStatus::Cancelled)]
  {
    let session =
      stack.node(&format!("target-{label}-trigger"), None, TaskProfile::Worker, None).await?;
    let worktree = worktree_with_source(&root.path().join(label))?;
    add_rust_target(&worktree)?;
    write_target_trigger(&stack, &session.id, status)?;
    stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
    stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;

    stack
      .adapter
      .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
      .await;

    assert!(
      !worktree.join("rust/target").exists(),
      "a {label} trigger is no wake that reuses the build"
    );
    assert_source_survives(&worktree)?;
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_unreadable_trigger_state_keeps_the_target_and_writes_an_error() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-unreadable-trigger", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  let triggers_dir = stack.store().session_dir(&session.id).join("triggers");
  std::fs::create_dir_all(&triggers_dir)?;
  std::fs::write(triggers_dir.join("broken.json"), "{\"status\": \"pending\",")?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
    .await;

  assert!(
    worktree.join("rust/target").is_dir(),
    "an unknown trigger state cannot release the build"
  );
  let events_path = stack.store().run_dir(&session.id, "work").join(run_records::RUN_EVENTS_NAME);
  let events = std::fs::read_to_string(events_path)?;
  let errors = events
    .lines()
    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    .filter(|event| event["type"] == event_types::ERROR)
    .count();
  assert_eq!(errors, 1, "the failed trigger read writes one error event: {events}");
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn every_run_outcome_removes_the_target_when_no_other_run_is_live() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let root = tempfile::tempdir()?;
  // A cancelled run ends as an interrupted run; blocked is a report the task sends, over a failed or completed run.
  for (label, outcome) in [
    ("completed", RunOutcomeKind::Success),
    ("failed", RunOutcomeKind::Failed),
    ("interrupted", RunOutcomeKind::Interrupted),
  ] {
    let session = stack.node(&format!("target-{label}"), None, TaskProfile::Worker, None).await?;
    let worktree = worktree_with_source(&root.path().join(label))?;
    add_rust_target(&worktree)?;
    stack.register(worktree_run(&session.id, "run", RunKind::Work, &worktree)).await?;
    stack.record_terminal(&session.id, "run", outcome).await?;

    stack
      .adapter
      .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "run")?)
      .await;

    assert!(!worktree.join("rust/target").exists(), "a {label} run end removes the build");
    assert_source_survives(&worktree)?;
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_kept_worktree_task_end_removes_the_target() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let root = tempfile::tempdir()?;
  let repo = root.path().join("repo");
  std::fs::create_dir(&repo)?;
  let task = TaskSpec {
    goal: "keep the worktree".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let session = stack.node("target-kept", None, TaskProfile::Worker, Some(task)).await?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "work", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "work", RunOutcomeKind::Success).await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "work")?)
    .await;

  assert!(
    !worktree.join("rust/target").exists(),
    "a kept worktree sheds its build when its last run ends"
  );
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn another_queued_run_in_the_worktree_keeps_the_target_until_it_ends() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-other-run", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "first", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "first", RunOutcomeKind::Failed).await?;
  stack.register(worktree_run(&session.id, "second", RunKind::Work, &worktree)).await?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "first")?)
    .await;
  assert!(worktree.join("rust/target").is_dir(), "a queued run in the worktree keeps the build");

  stack.record_terminal(&session.id, "second", RunOutcomeKind::Interrupted).await?;
  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "second")?)
    .await;
  assert!(!worktree.join("rust/target").exists(), "the last run's end removes the build");
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_run_registered_while_cleanup_waits_for_the_control_lock_keeps_the_target()
-> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-registration-race", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "finished", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "finished", RunOutcomeKind::Failed).await?;

  let guard = stack.store().control_lock().await;
  let adapter = stack.adapter.clone();
  let session_id = session.id.clone();
  let finished = recorded_run(&stack, &session.id, "finished")?;
  let cleanup = tokio::spawn(async move {
    adapter.remove_idle_worktree_target(&session_id, &finished).await;
  });
  tokio::task::yield_now().await;
  let queued = worktree_run(&session.id, "queued", RunKind::Work, &worktree);
  stack.store().register_run_locked(&guard, &session.id, queued, None).await?;
  drop(guard);
  cleanup.await?;

  assert!(
    worktree.join("rust/target").is_dir(),
    "registration before the locked check keeps the build"
  );
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_closed_queued_run_removes_the_target_without_removing_its_worktree() -> anyhow::Result<()>
{
  let stack = Stack::start(&result_script("unused")).await?;
  let root = tempfile::tempdir()?;
  let repo = root.path().join("repo");
  std::fs::create_dir(&repo)?;
  let task = TaskSpec {
    goal: "keep the worktree".to_string(),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let session = stack.node("target-closed-queued", None, TaskProfile::Worker, Some(task)).await?;
  let worktree = worktree_with_source(root.path())?;
  add_rust_target(&worktree)?;
  stack.register(worktree_run(&session.id, "queued", RunKind::Work, &worktree)).await?;
  stack.close(&session.id, "close-before-launch").await?;

  let settlement = stack.adapter.execute_run(&session.id, "queued").await?;

  assert!(settlement.withheld.is_some(), "the closed task withholds its queued run");
  assert!(
    !worktree.join("rust/target").exists(),
    "the settled queued run releases its build directory"
  );
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_run_under_a_closed_ancestor_is_withheld_and_stopped() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let root = stack.node("ancestor-closed-root", None, TaskProfile::Manager, None).await?;
  let session =
    stack.node("ancestor-closed-child", Some(&root.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&session.id, "queued", RunKind::Work).await?;
  stack.close(&root.id, "close-ancestor").await?;

  let settlement = stack.adapter.execute_run(&session.id, "queued").await?;

  let withheld = settlement.withheld.context("the closed ancestor withholds the queued run")?;
  assert!(withheld.contains(&root.id), "the withheld reason names the closed ancestor: {withheld}");
  let facts = stack.store().node_state(&session.id)?;
  assert!(facts.runs.stop_requested("queued", None), "the settled run carries a stop request");
  assert_eq!(facts.runs.terminal_outcome("queued")?, None, "the run is withheld, not launched");
  let withheld_records = stack
    .store()
    .load_all_facts(&session.id)?
    .iter()
    .filter(|fact| {
      fact.get("type").and_then(|value| value.as_str()) == Some(event_types::RUN_LAUNCH_WITHHELD)
    })
    .count();
  assert_eq!(withheld_records, 1, "the settle records one launch-withheld fact");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_worker_run_whose_ancestry_read_fails_settles_as_failed() -> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let missing_ancestor =
    stack.node("ancestry-missing-root", None, TaskProfile::Manager, None).await?;
  let parent = stack
    .node("ancestry-readable-parent", Some(&missing_ancestor.id), TaskProfile::Manager, None)
    .await?;
  let session =
    stack.node("ancestry-missing-child", Some(&parent.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&session.id, "queued", RunKind::Work).await?;
  // The grandparent's metadata leaves the store while the child still names its parent. The launch's ancestry read
  // answers not found, but the worker's parent remains available to receive the failed-run report.
  std::fs::remove_file(stack.store().metadata_path(&missing_ancestor.id))?;
  stack.store().invalidate_cache(&missing_ancestor.id);
  stack.store().invalidate_tree_index();

  let launch = stack.adapter.execute_run(&session.id, "queued").await;

  assert!(launch.is_err(), "the failed ancestry read fails the launch");
  let outcome = stack.store().node_state(&session.id)?.runs.terminal_outcome("queued")?;
  assert_eq!(
    outcome,
    Some(RunOutcomeKind::Failed),
    "the run settles as failed instead of waiting queued"
  );
  let launch_error = error_text(&stack, &session.id, "queued")?;
  assert!(
    launch_error.contains(&missing_ancestor.id),
    "the failure reason names the missing ancestor: {launch_error}"
  );
  settle_until(|| Ok(!stack.child_reports(&parent.id)?.is_empty())).await?;
  let reports = stack.child_reports(&parent.id)?;
  assert_eq!(reports.len(), 1, "the worker sends one failure report to its parent: {reports:?}");
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  assert!(
    reports[0]["summary"].as_str().unwrap_or_default().contains(&missing_ancestor.id),
    "the parent's report carries the failed ancestry read: {reports:?}"
  );
  Ok(())
}

/// A session whose parent metadata is gone breaks its own ancestry reads, but the index still
/// builds: an unrelated tree's queued run launches and finishes.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_run_in_an_unrelated_tree_launches_despite_a_missing_parent() -> anyhow::Result<()>
{
  let stack = Stack::start(&result_script("unused")).await?;
  let missing_ancestor =
    stack.node("orphan-missing-root", None, TaskProfile::Manager, None).await?;
  stack.node("orphan-child", Some(&missing_ancestor.id), TaskProfile::Worker, None).await?;
  std::fs::remove_file(stack.store().metadata_path(&missing_ancestor.id))?;
  stack.store().invalidate_cache(&missing_ancestor.id);
  stack.store().invalidate_tree_index();

  let manager = stack.node("healthy-root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "healthy-worker",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("unrelated work", Some(TaskType::ScriptRun))),
    )
    .await?;
  stack.queue_run(&worker.id, "queued", RunKind::Work).await?;

  let settlement = stack.adapter.execute_run(&worker.id, "queued").await?;

  assert_eq!(settlement.outcome.as_deref(), Some("success"), "{settlement:?}");
  assert!(settlement.withheld.is_none(), "{settlement:?}");
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;
  settle_node(&stack, &manager.id).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_manager_turn_without_input_under_a_closed_ancestor_settles_on_dispatch()
-> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let root = stack.node("void-closed-root", None, TaskProfile::Manager, None).await?;
  let child = stack.node("void-closed-child", Some(&root.id), TaskProfile::Manager, None).await?;
  stack.queue_run(&child.id, "queued", RunKind::ManagerTurn).await?;
  stack.close(&root.id, "close-ancestor").await?;

  let decision = stack.dispatch.dispatch_pending(&child.id).await?;

  assert_eq!(decision["launch"], false);
  let deadline = std::time::Instant::now() + Duration::from_secs(10);
  while !stack.store().node_state(&child.id)?.runs.stop_requested("queued", None) {
    anyhow::ensure!(
      std::time::Instant::now() < deadline,
      "the queued manager turn settles under the closed ancestor"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_refused_target_removal_is_written_to_the_run_and_keeps_the_outcome() -> anyhow::Result<()>
{
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-refused", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = worktree_with_source(root.path())?;
  // The build directory is a symlink to a directory the worktree does not own: the removal refuses it.
  let elsewhere = root.path().join("elsewhere");
  std::fs::create_dir_all(worktree.join("rust"))?;
  std::fs::create_dir(&elsewhere)?;
  let target = worktree.join("rust/target");
  std::os::unix::fs::symlink(&elsewhere, &target)?;
  stack.register(worktree_run(&session.id, "run", RunKind::Work, &worktree)).await?;
  stack.record_terminal(&session.id, "run", RunOutcomeKind::Failed).await?;
  let run_dir = stack.store().run_dir(&session.id, "run");
  std::fs::create_dir_all(&run_dir)?;

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "run")?)
    .await;

  assert!(std::fs::symlink_metadata(&target)?.file_type().is_symlink(), "the refused link stays");
  assert!(elsewhere.is_dir(), "the directory the link names is never touched");
  let events = std::fs::read_to_string(run_dir.join(run_records::RUN_EVENTS_NAME))?;
  assert!(
    events.contains("refusing to remove the symlink"),
    "the run records the refusal: {events}"
  );
  assert!(events.contains(&target.display().to_string()), "the run records the path: {events}");
  let facts = stack.store().node_state(&session.id)?;
  assert_eq!(facts.runs.terminal_outcome("run")?, Some(RunOutcomeKind::Failed));
  assert_source_survives(&worktree)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_symlinked_rust_directory_cannot_redirect_target_removal_outside_the_worktree()
-> anyhow::Result<()> {
  let stack = Stack::start(&result_script("unused")).await?;
  let session = stack.node("target-rust-symlink", None, TaskProfile::Worker, None).await?;
  let root = tempfile::tempdir()?;
  let worktree = root.path().join("worktree");
  std::fs::create_dir(&worktree)?;
  std::fs::write(worktree.join("uncommitted.txt"), "work in progress\n")?;
  let external = root.path().join("external");
  add_rust_target(&external)?;
  std::os::unix::fs::symlink(external.join("rust"), worktree.join("rust"))?;
  let run = worktree_run(&session.id, "run", RunKind::Work, &worktree);
  stack.register(run).await?;
  stack.record_terminal(&session.id, "run", RunOutcomeKind::Failed).await?;
  let run_dir = stack.store().run_dir(&session.id, "run");

  stack
    .adapter
    .remove_idle_worktree_target(&session.id, &recorded_run(&stack, &session.id, "run")?)
    .await;

  assert!(external.join("rust/target").is_dir(), "the target behind the parent symlink stays");
  assert_eq!(std::fs::read_to_string(worktree.join("uncommitted.txt"))?, "work in progress\n");
  let events = std::fs::read_to_string(run_dir.join(run_records::RUN_EVENTS_NAME))?;
  assert!(
    events.contains("refusing to remove rust/target through the symlink"),
    "the refusal is recorded"
  );
  assert!(
    events.contains(&worktree.join("rust/target").display().to_string()),
    "the target path is recorded"
  );
  Ok(())
}

/// A resumed run whose previous run ran 919 commands: its events log alone is over one argument's 128 KiB limit. The
/// handoff caps the summary that the launch prompt carries, and the codex launch sends that prompt on stdin, so no
/// argument of the resumed command carries it and the launch does not fail with `Argument list too long`.
#[tokio::test]
#[ignore = "integration"]
async fn a_resumed_run_after_919_commands_sends_its_prompt_on_codex_stdin() -> anyhow::Result<()> {
  const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
  const CODEX_CONVERSATION: &str = "0195c4f2-3c1a-7b0e-9d2e-1a2b3c4d5e6f";
  let stack = scripted_stack(&Scripts::new(Vec::new())).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("w", Some(&manager.id), TaskProfile::Worker, None).await?;
  let previous =
    register_run(&stack, work_run(&worker.id, "run-previous", None), "## Goal\n\nsynthetic\n")
      .await?;

  let mut events = String::new();
  for index in 0..919 {
    let id = format!("call-{index}");
    let command = format!("cargo test --package synthetic-{index:04} -- {}", "x".repeat(120));
    let call = json!({"type": "assistant", "message": {"content": [
      {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}},
    ]}});
    let result = json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": id, "content": "ok"},
    ]}});
    events.push_str(&format!("{call}\n{result}\n"));
  }
  let run_dir = stack.store().run_dir(&worker.id, &previous.id);
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(run_dir.join(run_records::RUN_EVENTS_NAME), &events)?;
  assert!(
    events.len() > MAX_ARGUMENT_BYTES,
    "the previous run's events alone pass the argument limit"
  );

  let note = handoff::handoff(
    &stack.features,
    &worker,
    handoff::HandoffSource::WorkerRun { run: &previous },
    "the previous run ended on a CI wake",
  )?
  .note;
  assert!(note.len() < MAX_ARGUMENT_BYTES, "the handoff note is {} bytes", note.len());
  assert!(note.contains("synthetic-0918"), "the newest step stays in the capped summary");
  let prompt = format!("{note}\n\nFix the failing check.");

  let launch =
    LaunchArgs { resume_session_id: Some(CODEX_CONVERSATION.to_string()), ..LaunchArgs::default() };
  let backend = charliebot_backends::drivers::codex::CodexBackend::from_launch(
    PathBuf::from("/synthetic/bin/codex"),
    Path::new("/synthetic/home/.local/bin"),
    "gpt-5.5",
    &charliebot_backends::drivers::codex::CodexOptions::default(),
    None,
    launch,
    SessionCgroupConfig::disabled(),
  )?;
  let argv = AgentBackend::build_command(&backend, &prompt)?;
  assert_eq!(
    argv.last().map(String::as_str),
    Some("-"),
    "codex reads the prompt from stdin: {argv:?}"
  );
  assert!(argv.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{argv:?}");
  assert_eq!(AgentBackend::stdin_prompt(&backend, &prompt).as_deref(), Some(prompt.as_str()));
  Ok(())
}

/// A quick-edit task whose spec declares `output` as its one Expected Outputs line.
fn spec_declaring(output: &Path) -> TaskSpec {
  TaskSpec {
    goal: format!("Write the report.\n\n## Expected Outputs\n- {}\n", output.display()),
    task_type: Some(TaskType::QuickEdit),
    ..TaskSpec::default()
  }
}

/// Lists the outputs check in the stack's served hook list. The test fixtures write an empty list, which runs no check.
fn list_outputs_check(stack: &Stack) -> anyhow::Result<()> {
  let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
  std::fs::write(list, json!(["expected-outputs"]).to_string())?;
  Ok(())
}

/// One turn of a worker: it pins the native conversation `native-1`, writes `write` when given, and ends with `text`.
fn turn_script(write: Option<&Path>, text: &str) -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let write = write
    .map(|path| {
      format!(
        "mkdir -p '{}' && printf 'report\\n' > '{}'; ",
        path.parent().expect("an output has a parent").display(),
        path.display()
      )
    })
    .unwrap_or_default();
  format!("{write}printf '%s\\n' '{init}'; {}", result_script(text))
}

/// A worker whose turn ends without its declared output is handed the missing line in that turn. The continuation
/// writes the file, and the task closes completed with one report to its manager, from one run.
#[tokio::test]
#[ignore = "integration"]
async fn a_missing_declared_output_is_handed_back_in_the_same_turn() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let scripts = Scripts::new(vec![
    turn_script(None, "the report is in my reply"),
    turn_script(Some(&output), "written"),
  ]);
  let stack = scripted_stack_on_home(&scripts, home).await?;
  list_outputs_check(&stack)?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(spec_declaring(&output))).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Write the report.", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "the handback continues the turn in one more process");
  assert!(
    builds[1].prompt_contains(&output.display().to_string()),
    "the continuation names the missing line"
  );
  assert!(output.is_file(), "the continuation wrote the declared output");
  assert_eq!(stack.run_ids_of_kind(&worker.id, RunKind::Work)?, [run], "the handback adds no run");
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

/// A worker whose turn ends without its declared output while its own trigger is pending gets no handback, and its task
/// stays open. Once the trigger has fired or was cancelled, a turn that still lacks the output is handed the line.
#[tokio::test]
#[ignore = "integration"]
async fn a_missing_output_is_handed_back_only_when_no_trigger_is_pending() -> anyhow::Result<()> {
  for spent in [TriggerStatus::Fired, TriggerStatus::Cancelled] {
    let home = Arc::new(tempfile::tempdir()?);
    let output = home.path().join("artifacts").join("report.md");
    let scripts = Scripts::new(vec![
      turn_script(None, "waiting for the job"),
      turn_script(None, "the report is in my reply"),
      turn_script(Some(&output), "written"),
    ]);
    let stack = scripted_stack_on_home(&scripts, home).await?;
    list_outputs_check(&stack)?;
    let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
    let worker = stack
      .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec_declaring(&output)))
      .await?;
    let mut trigger = PendingTrigger {
      id: trigger_files::fresh_uuid(),
      session_id: worker.id.clone(),
      fire_at: UtcDateTime::parse("2099-01-01T00:00:00+00:00")?,
      message: "the job ends".to_string(),
      created_at: UtcDateTime::now(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    let session_dir = stack.store().session_dir(&worker.id);
    trigger_files::write_trigger(&session_dir, &trigger)?;

    stack
      .dispatch
      .admit_input(&worker.id, event_types::USER, "Write the report.", "user", json!({}))
      .await?;
    let waiting = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
    assert_eq!(stack.wait_terminal(&worker.id, &waiting).await?, RunOutcomeKind::Success);
    settle_node(&stack, &worker.id).await?;
    assert_eq!(scripts.builds().len(), 1, "a pending trigger ends the turn without a handback");
    assert_eq!(stack.store().task_state(&worker.id)?, "open");
    assert!(stack.child_reports(&manager.id)?.is_empty());

    trigger.status = spent;
    trigger_files::write_trigger(&session_dir, &trigger)?;
    stack
      .dispatch
      .admit_input(&worker.id, event_types::USER, "The wait is over.", "user", json!({}))
      .await?;
    let woken = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
    assert_eq!(stack.wait_terminal(&worker.id, &woken).await?, RunOutcomeKind::Success);
    settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

    let builds = scripts.builds();
    assert_eq!(builds.len(), 3, "with no pending trigger the turn is handed back");
    assert!(builds[2].prompt_contains(&output.display().to_string()));
    assert!(output.is_file(), "the continuation wrote the declared output");
    assert_eq!(stack.child_reports(&manager.id)?[0]["outcome"], "completed");
  }
  Ok(())
}

/// A worker that declares a blocker sends one blocked report to its manager without an output handback.
#[tokio::test]
#[ignore = "integration"]
async fn a_blocked_worker_reports_to_its_manager_without_a_missing_output_handback()
-> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let scripts =
    Scripts::new(vec![turn_script(None, "BLOCKED: the user must approve the server login")]);
  let stack = scripted_stack_on_home(&scripts, home).await?;
  list_outputs_check(&stack)?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(spec_declaring(&output))).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Write the report.", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  assert_eq!(scripts.builds().len(), 1, "a blocked report ends the turn without a handback");
  assert_eq!(
    stack.run_ids_of_kind(&worker.id, RunKind::Work)?,
    [run],
    "the blocked report adds no run"
  );
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("the blocked report has a summary")?;
  assert!(summary.starts_with("BLOCKED: the user must approve the server login"), "{summary}");
  Ok(())
}

/// A turn that never writes its declared output is handed the line eight times, then ends. The task closes blocked, and
/// its report names the missing line and the eight handbacks.
#[tokio::test]
#[ignore = "integration"]
async fn an_output_never_written_ends_after_eight_handbacks_and_closes_blocked()
-> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let turns = (0..9).map(|turn| turn_script(None, &format!("turn {turn} ended without the file")));
  let scripts = Scripts::new(turns.collect());
  let stack = scripted_stack_on_home(&scripts, home).await?;
  list_outputs_check(&stack)?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(spec_declaring(&output))).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Write the report.", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  assert_eq!(scripts.builds().len(), 9, "the first turn and eight handbacks, then the turn ends");
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "blocked");
  let summary = reports[0]["summary"].as_str().context("the blocked report has a summary")?;
  assert!(summary.contains(&format!("missing expected output: {}", output.display())), "{summary}");
  assert!(summary.contains(&format!("expected output handbacks in run {run}: 8")), "{summary}");
  Ok(())
}

/// A turn whose declared output is present when it ends is not handed back: one process, one completed report.
#[tokio::test]
#[ignore = "integration"]
async fn a_present_declared_output_is_not_handed_back() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let scripts = Scripts::new(vec![turn_script(Some(&output), "written")]);
  let stack = scripted_stack_on_home(&scripts, home).await?;
  list_outputs_check(&stack)?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(spec_declaring(&output))).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Write the report.", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
  assert_eq!(stack.wait_terminal(&worker.id, &run).await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  assert_eq!(scripts.builds().len(), 1, "a present output ends the turn with no handback");
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

// ---------------------------------------------------------------------------
// Outside stops
// ---------------------------------------------------------------------------

/// A script whose process holds until a signal ends it.
fn holding_script() -> String {
  "sleep 30".to_string()
}

/// Waits until a launched run has its process, then returns the process's pid.
async fn launched_pid(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<u32> {
  settle_until(|| {
    Ok(stack.store().read_run_sync(session_id, run_id)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let run = stack.store().read_run_sync(session_id, run_id)?;
  Ok(run.and_then(|run| run.pid).expect("the launched run records its pid"))
}

/// Waits until the run's raw log holds the init event that names `native_id` as the run's
/// conversation — the line the run's finish reads for its native session id, so a stop sent after
/// this wait leaves the continuation a conversation to resume.
async fn native_session_in_raw_log(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  native_id: &str,
) -> anyhow::Result<()> {
  let raw_log = stack.store().run_dir(session_id, run_id).join(run_records::RAW_LOG_NAME);
  settle_until(|| {
    let Ok(log) = std::fs::read_to_string(&raw_log) else { return Ok(false) };
    Ok(log.lines().any(|line| {
      serde_json::from_str::<Value>(line).is_ok_and(|event| {
        event.get("type").and_then(Value::as_str) == Some("system")
          && event.get("subtype").and_then(Value::as_str) == Some("init")
          && event.get("session_id").and_then(Value::as_str) == Some(native_id)
      })
    }))
  })
  .await
}

/// The continuation of a stopped run: the run whose record names it in `retry_of_run_id`.
fn continuation_of(
  stack: &Stack,
  session_id: &str,
  stopped: &str,
) -> anyhow::Result<Option<RunRecord>> {
  Ok(
    stack
      .store()
      .list_run_records_sync(session_id)?
      .into_iter()
      .find(|run| run.retry_of_run_id.as_deref() == Some(stopped)),
  )
}

/// Sends SIGTERM to a run's process group from outside CharlieBot, as a stray signal does.
fn sigterm_from_outside(pid: u32) {
  // SAFETY: a negative pid addresses the process group that the scripted run leads, and no other
  // group.
  unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
}

/// A worker run that a SIGTERM from outside ends continues once in its own task, and the parent
/// gets no failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_run_stopped_from_outside_continues_once_in_its_task() -> anyhow::Result<()> {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let scripts = Scripts::new(vec![
    format!("printf '%s\\n' '{init}'; {}", holding_script()),
    result_script("resumed"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  let input =
    stack.dispatch.admit_input(&worker.id, event_types::USER, "ship it", "user", json!({})).await?;
  let input_id = input["id"].as_str().expect("an admitted input has an id").to_string();
  let run = RunRecord { input_event_ids: vec![input_id], ..work_run(&worker.id, "run-work", None) };
  register_run(&stack, run, "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  native_session_in_raw_log(&stack, &worker.id, "run-work", "native-1").await?;
  sigterm_from_outside(pid);
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(continuation_of(&stack, &worker.id, "run-work")?.is_some())).await?;
  let continued =
    continuation_of(&stack, &worker.id, "run-work")?.expect("the stopped run has a continuation");
  let outcome = stack.wait_terminal(&worker.id, &continued.id).await?;
  assert_eq!(
    outcome,
    RunOutcomeKind::Success,
    "{}",
    error_text(&stack, &worker.id, &continued.id)?
  );
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    2,
    "one continuation, no more"
  );
  let builds = scripts.builds();
  assert_eq!(
    builds[1].launch.extra_flags,
    ["--resume", "native-1"],
    "the continuation resumes the conversation"
  );
  settle_node(&stack, &manager.id).await?;
  let outcomes: Vec<Value> =
    stack.child_reports(&manager.id)?.iter().map(|report| report["outcome"].clone()).collect();
  assert!(!outcomes.contains(&json!("failed")), "the parent gets no failure report: {outcomes:?}");
  Ok(())
}

/// A first work run claims no input events — its input is the launch prompt — so its
/// outside-stop continuation composes no batch; it still resumes the conversation and continues.
#[tokio::test]
#[ignore = "integration"]
async fn a_first_work_run_stopped_from_outside_continues_in_its_conversation() -> anyhow::Result<()>
{
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let scripts = Scripts::new(vec![
    format!("printf '%s\\n' '{init}'; {}", holding_script()),
    result_script("resumed"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  native_session_in_raw_log(&stack, &worker.id, "run-work", "native-1").await?;
  sigterm_from_outside(pid);
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(continuation_of(&stack, &worker.id, "run-work")?.is_some())).await?;
  let continued =
    continuation_of(&stack, &worker.id, "run-work")?.expect("the stopped run has a continuation");
  let outcome = stack.wait_terminal(&worker.id, &continued.id).await?;
  assert_eq!(
    outcome,
    RunOutcomeKind::Success,
    "{}",
    error_text(&stack, &worker.id, &continued.id)?
  );
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    2,
    "one continuation, no more"
  );
  let builds = scripts.builds();
  assert_eq!(
    builds[1].launch.extra_flags,
    ["--resume", "native-1"],
    "the continuation resumes the conversation"
  );
  Ok(())
}

/// A continuation that an outside SIGTERM stops again is not continued: its parent gets the
/// failure, which names the signal and says a continuation was tried.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_outside_stop_reports_to_the_parent_with_the_continuation_tried()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), holding_script()]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let first = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(first);
  settle_until(|| Ok(continuation_of(&stack, &worker.id, "run-work")?.is_some())).await?;
  let continued =
    continuation_of(&stack, &worker.id, "run-work")?.expect("the stopped run has a continuation");
  let second = launched_pid(&stack, &worker.id, &continued.id).await?;
  guard.track_run(&worker.id, &continued.id).await?;
  sigterm_from_outside(second);
  assert_eq!(stack.wait_terminal(&worker.id, &continued.id).await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    2,
    "a continuation is never continued again"
  );
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(summary.contains("SIGTERM") && summary.contains("continuation"), "{summary}");
  Ok(())
}

/// A stop that CharlieBot asked for stays final: the run ends interrupted and nothing continues it.
#[tokio::test]
#[ignore = "integration"]
async fn a_requested_stop_of_a_worker_run_starts_no_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  stack.store().request_stop(&worker.id, "run-work", "operator-stop").await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Interrupted);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(continuation_of(&stack, &worker.id, "run-work")?.is_none(), "a requested stop is final");
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A stop that is recorded after a run's process ends and before its finish stays final: the stop
/// facts are read after the finish, so the run that an outside SIGTERM ended starts no
/// continuation.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_recorded_between_a_run_end_and_its_finish_starts_no_continuation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::BeforeFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  let control = stack.store().control_lock().await;
  stack
    .store()
    .append_stop_request_locked(&control, &worker.id, "run-work", "operator-stop")
    .await?;
  drop(control);
  gate.released.notify_one();
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Interrupted);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_none(),
    "a stop recorded before the finish is final"
  );
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A stop that a user requests after a run's finish and before its continuation exists prevents the
/// continuation: the stop is recorded for the SIGTERM-ended run, and the run stays failed with no
/// continuation.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_recorded_after_the_finish_and_before_the_continuation_starts_no_continuation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::AfterFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  let stop = stack.store().request_stop(&worker.id, "run-work", "operator-stop").await?;
  assert!(stop.stop_requested, "a stop after the finish is recorded while no continuation exists");
  assert_eq!(stop.outcome, Some(RunOutcomeKind::Failed));
  gate.released.notify_one();
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_none(),
    "a stop recorded after the finish is final"
  );
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A second driver of a run whose process is live waits until the run's end has settled, the continuation included. The
/// end holds after its finish, so the driver must not return the first run's failed outcome while no continuation exists.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_driver_of_a_live_run_waits_for_its_outside_stop_continuation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("continued")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::AfterFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  let adapter = Arc::clone(&stack.adapter);
  let session_id = worker.id.clone();
  let driver = tokio::spawn(async move {
    charliebot_services::sequence::SequenceExecutor::launch_and_settle(
      adapter.as_ref(),
      &session_id,
      "run-work",
      None,
    )
    .await
  });
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  // Long enough for the driver to read the terminal fact, which its poll does every 200 ms.
  tokio::time::sleep(Duration::from_secs(2)).await;
  assert!(!driver.is_finished(), "the second driver returned before the run's end settled");
  gate.released.notify_one();

  let settlement = driver.await??;
  assert_eq!(settlement.outcome.as_deref(), Some("failed"));
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_some(),
    "the second driver returns only after the continuation exists"
  );
  Ok(())
}

/// A driver that enters after a run's finish and before its outside-stop decision reads the finish's terminal fact, and it
/// waits for the continuation as a driver that was already waiting does: it returns the stopped run's outcome only once the
/// end has settled.
#[tokio::test]
#[ignore = "integration"]
async fn a_driver_entering_after_the_finish_waits_for_the_outside_stop_continuation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("continued")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::AfterFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  // The finish has written the terminal fact, and the end waits at the gate before its outside-stop decision.
  let adapter = Arc::clone(&stack.adapter);
  let session_id = worker.id.clone();
  let driver = tokio::spawn(async move {
    charliebot_services::sequence::SequenceExecutor::launch_and_settle(
      adapter.as_ref(),
      &session_id,
      "run-work",
      None,
    )
    .await
  });
  tokio::time::sleep(Duration::from_secs(2)).await;
  assert!(!driver.is_finished(), "the late driver returned before the run's end settled");
  gate.released.notify_one();

  let settlement = driver.await??;
  assert_eq!(settlement.outcome.as_deref(), Some("failed"));
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_some(),
    "the late driver returns only after the continuation exists"
  );
  Ok(())
}

/// A chat cancel that a user sends after a run's finish and before its continuation exists prevents the continuation:
/// the cancel records its stop for the SIGTERM-ended run, and no continuation starts.
#[tokio::test]
#[ignore = "integration"]
async fn a_chat_cancel_after_the_finish_and_before_the_continuation_starts_no_continuation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::AfterFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  let requested =
    charliebot_tasks::chat_cancel::stop_live_runs(&stack.features, &worker.id).await?;
  assert_eq!(
    requested, 1,
    "a chat cancel after the finish records the stop of the SIGTERM-ended run"
  );
  gate.released.notify_one();
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_none(),
    "a chat cancel recorded after the finish is final"
  );
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// An operator's retry that lands after the finish and before the continuation is the run's one
/// retry: the continuation starts none beside it, so two retries of the run never work in its
/// worktree at once.
#[tokio::test]
#[ignore = "integration"]
async fn an_operator_retry_before_the_continuation_starts_no_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  let gate = stack
    .adapter
    .hold_run_end_for_test("run-work", charliebot_tasks::execution::RunEndPoint::AfterFinish);
  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  task_sessions::create_retry(
    stack.store(),
    &stack.cfg,
    &worker.id,
    "operator-retry",
    "run-work",
    None,
    None,
  )
  .await?;
  gate.released.notify_one();
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| {
    Ok(
      retry_count(&stack, &worker.id, "run-work")? == 2
        || !stack.child_reports(&manager.id)?.is_empty(),
    )
  })
  .await?;
  assert_eq!(
    retry_count(&stack, &worker.id, "run-work")?,
    1,
    "the operator's retry is the one retry"
  );
  let continuation =
    charliebot_tasks::execution::TaskExecutionAdapter::outside_stop_continuation_id(
      &worker.id, "run-work",
    );
  assert!(
    stack.store().read_run_sync(&worker.id, &continuation)?.is_none(),
    "no continuation beside it"
  );
  Ok(())
}

/// The runs that retry the given run, as the store lists them.
fn retry_count(stack: &Stack, session_id: &str, stopped: &str) -> anyhow::Result<usize> {
  Ok(
    stack
      .store()
      .list_run_records_sync(session_id)?
      .iter()
      .filter(|run| run.retry_of_run_id.as_deref() == Some(stopped))
      .count(),
  )
}

/// A SIGTERM that CharlieBot sends itself, through the same kill helper its stops use, is the
/// runtime's stop: the run ends failed and nothing continues it, as a stop without a durable fact
/// would otherwise read as one from outside.
#[tokio::test]
#[ignore = "integration"]
async fn a_sigterm_the_runtime_sends_starts_no_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  assert!(charliebot_agents::transport::kill::kill_process_group(
    pid,
    nix::sys::signal::Signal::SIGTERM
  ));
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_none(),
    "a SIGTERM the runtime sent is final"
  );
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A process that a SIGKILL ends, as a session memory cap does, starts no continuation.
#[tokio::test]
#[ignore = "integration"]
async fn a_run_killed_by_sigkill_starts_no_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  // SAFETY: a negative pid addresses the process group that the scripted run leads, and no other
  // group.
  unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(
    continuation_of(&stack, &worker.id, "run-work")?.is_none(),
    "a SIGKILL end is not an outside stop"
  );
  Ok(())
}

/// An operator's cancel stops the run through the cancel path, and nothing continues it.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancel_of_a_worker_run_starts_no_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  stack
    .completion
    .cancel_task(
      &worker.id,
      "cancel-run-work",
      "stop",
      &CallerIdentity::Operator { session_id: None },
    )
    .await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Interrupted);

  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  assert!(continuation_of(&stack, &worker.id, "run-work")?.is_none(), "a cancel is final");
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A server shutdown lets the run's process go on without a signal from CharlieBot, and starts no
/// continuation.
#[tokio::test]
#[ignore = "integration"]
async fn a_server_shutdown_lets_a_worker_run_go_without_a_continuation() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![holding_script(), result_script("never")]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node(
      "w",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("ship it", Some(TaskType::QuickEdit))),
    )
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "ship it").await?;

  stack.adapter.launch(&worker.id, "run-work")?;
  let pid = launched_pid(&stack, &worker.id, "run-work").await?;
  guard.track_run(&worker.id, "run-work").await?;
  charliebot_tasks::recovery::let_go_step(Arc::clone(&stack.adapter)).await?;

  // SAFETY: signal 0 only probes the process group that the scripted run leads.
  assert_eq!(
    unsafe { libc::kill(-(pid as libc::pid_t), 0) },
    0,
    "the let-go leaves the run's process running"
  );
  assert!(continuation_of(&stack, &worker.id, "run-work")?.is_none(), "a shutdown is final");
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A review run that an outside stop ends continues once, as a review of the same work run. The
/// review is the work run's first attempt, under the id its follow-up gives that attempt.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_run_stopped_from_outside_continues_once() -> anyhow::Result<()> {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-review"});
  let scripts = Scripts::new(vec![
    format!("printf '%s\\n' '{init}'; {}", holding_script()),
    result_script("review resumed"),
  ]);
  let stack = scripted_stack(&scripts).await?;
  let guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", None)))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  // The work run's terminal fact without the dispatcher's follow-up, which would close the task
  // before the review.
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  let review_id = charliebot_store::control_events::stable_run_id(&worker.id, "review:run-work:1");
  let input = stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "review it", "user", json!({}))
    .await?;
  let input_id = input["id"].as_str().expect("an admitted input has an id").to_string();
  let review = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    review_of_run_id: Some("run-work".to_string()),
    input_event_ids: vec![input_id],
    ..synthetic_run(&worker.id, &review_id, RunKind::Review)
  };
  stack.register(review).await?;

  stack.dispatch.dispatch_pending(&worker.id).await?;
  let pid = launched_pid(&stack, &worker.id, &review_id).await?;
  guard.track_run(&worker.id, &review_id).await?;
  native_session_in_raw_log(&stack, &worker.id, &review_id, "native-review").await?;
  sigterm_from_outside(pid);
  assert_eq!(stack.wait_terminal(&worker.id, &review_id).await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(continuation_of(&stack, &worker.id, &review_id)?.is_some())).await?;
  let continued = continuation_of(&stack, &worker.id, &review_id)?
    .expect("the stopped review has a continuation");
  assert_eq!(continued.kind, RunKind::Review);
  assert_eq!(continued.review_of_run_id.as_deref(), Some("run-work"));
  let outcome = stack.wait_terminal(&worker.id, &continued.id).await?;
  assert_eq!(
    outcome,
    RunOutcomeKind::Success,
    "{}",
    error_text(&stack, &worker.id, &continued.id)?
  );
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    3,
    "the work run, the review and its continuation"
  );
  Ok(())
}

/// A verify run that exits 0 with a raw provider refusal and no `RESULT:` trailer is an empty verdict: its member
/// records a failure and cools until the reset the refusal states, and the verify run's delivery carries no verdict.
#[tokio::test]
#[ignore = "integration"]
async fn an_exit_zero_verify_run_with_a_refusal_and_no_result_trailer_cools_its_member()
-> anyhow::Result<()> {
  let refusal = "Reached free model rate limit. Resets in 2h";
  let scripts = Scripts::new(vec![result_script(refusal), result_script("report noted")]);
  let stack = scripted_stack(&scripts).await?;
  let process_guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let verify_task = TaskSpec {
    goal: "confirm the change".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::Verify),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let verify = stack.node("v", Some(&manager.id), TaskProfile::Worker, Some(verify_task)).await?;
  stack
    .dispatch
    .admit_input(&verify.id, event_types::USER, "verify the result", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&verify.id).await?)?;
  process_guard.track_run(&verify.id, &run).await?;
  assert_eq!(
    stack.wait_terminal(&verify.id, &run).await?,
    RunOutcomeKind::Success,
    "the run exits 0"
  );
  settle_node(&stack, &verify.id).await?;
  process_guard.track_all()?;

  let record = stack.store().read_run_sync(&verify.id, &run)?.expect("the verify run is recorded");
  let backend = record.backend.clone().expect("the verify run names its backend");
  let out_until =
    recorded_until(&stack.pool, &backend)?.expect("the refused member is recorded out");
  let remaining = out_until - OffsetDateTime::now_utc();
  assert!(
    remaining > TimeDuration::hours(1),
    "the member cools until the stated reset, got {remaining}"
  );
  assert!(cooled_until(&stack.pool, &backend)?.is_some(), "the member is out of the pool now");
  Ok(())
}

/// A verify run that a rate limit ends has no `RESULT:` trailer for that reason: its model is held until the stated
/// reset as a quota error, and the parent's report names that time. The reset is sooner than the iteration cooldown,
/// which would otherwise outlast it.
#[tokio::test]
#[ignore = "integration"]
async fn a_verify_run_refused_by_a_rate_limit_records_only_that_failure() -> anyhow::Result<()> {
  let resets_at = OffsetDateTime::now_utc().unix_timestamp() + 300;
  let rejected = json!({
    "type": "rate_limit_event",
    "rate_limit_info": {"status": "rejected", "resetsAt": resets_at},
  });
  let scripts = Scripts::new(vec![events_script(&[rejected], 1), result_script("report noted")]);
  let stack = scripted_stack(&scripts).await?;
  let process_guard = StackProcessGuard::new(&stack);
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let verify = stack
    .node(
      "v",
      Some(&manager.id),
      TaskProfile::Worker,
      Some(spec("confirm the change", Some(TaskType::Verify))),
    )
    .await?;
  stack
    .dispatch
    .admit_input(&verify.id, event_types::USER, "verify the result", "user", json!({}))
    .await?;
  let run = launched_run_id(&stack.dispatch.dispatch_pending(&verify.id).await?)?;
  process_guard.track_run(&verify.id, &run).await?;
  assert_eq!(stack.wait_terminal(&verify.id, &run).await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  settle_node(&stack, &verify.id).await?;
  process_guard.track_all()?;

  let entry = recorded(&stack.pool, BACKEND_ID)?.expect("the refused model is recorded out");
  assert_eq!(entry.reason.event_reason(), event_types::QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(entry.out_until.into_inner().unix_timestamp(), resets_at);
  let reports = stack.child_reports(&manager.id)?;
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  let held = format!("quota_error, recovers at {}", format_minutes(entry.out_until));
  assert!(summary.contains(&held), "{reports:?}");
  Ok(())
}

// ---------------------------------------------------------------------------
// The model fallback notice: a worker run whose process falls back writes one
// `model_fallback_notice` while the run is live, and a cancelled run keeps it.
// ---------------------------------------------------------------------------

/// The scripted backend type whose lifecycle is the real Claude Code fallback detector.
const FALLBACK_BACKEND_TYPE: &str = "fallback_script";
/// Lines 1-18 of the captured Claude Code fallback stream: a session-scope refusal fallback to
/// `claude-opus-4-8` and the substitute's answer.
const FALLBACK_EVENTS: &str = include_str!("fixtures/cli_fallback_events.ndjson");

/// The lifecycle of `fallback_script`: the real detector, so a run's events exercise the detection a cc-claude
/// process's events do.
struct FallbackLifecycle;

impl charliebot_services::backend::BackendLifecycle for FallbackLifecycle {
  fn fallback_detector(
    &self,
    option: &BackendOption,
  ) -> Option<Box<dyn charliebot_services::backend::FallbackDetector>> {
    charliebot_backends::drivers::claude_code::fallback_notice::ClaudeFallbackDetector::new(option)
      .map(|detector| Box::new(detector) as Box<dyn charliebot_services::backend::FallbackDetector>)
  }
}

fn register_fallback_backend(
  registry: &mut RuntimeHooks,
) -> Result<(), charliebot_services::HookError> {
  registry.backend_type(scripted_type(
    FALLBACK_BACKEND_TYPE,
    charliebot_services::backend::BackendTraits {
      resume: charliebot_services::backend::ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: charliebot_services::backend::ReviewImageReads::None,
    },
    Some(Arc::new(FallbackLifecycle)),
  ))
}

/// A `/bin/sh` script that prints the first `count` lines of the captured stream, then runs `tail`.
fn fallback_events_script(count: usize, tail: &str) -> String {
  let events =
    FALLBACK_EVENTS.lines().take(count).map(|line| format!("{line}\n")).collect::<String>();
  format!("cat <<'CB_FALLBACK_EVENTS'\n{events}CB_FALLBACK_EVENTS\n{tail}\n")
}

/// A stack whose `fake` option runs `fallback_script` processes, with the fallback lifecycle registered.
async fn fallback_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
  let mut option = scripts.option(BACKEND_ID, FALLBACK_BACKEND_TYPE);
  option.model = "claude-opus-5-6".to_string();
  let stack = Stack::start_with_package(
    vec![option],
    vec![BACKEND_ID.to_string()],
    ("test.fallback_backend", register_fallback_backend),
  )
  .await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// The `model_fallback_notice` facts of a run's events log.
fn fallback_notices(log: &[Value]) -> Vec<&Value> {
  log.iter().filter(|event| event["type"] == event_types::MODEL_FALLBACK_NOTICE).collect()
}

/// A worker run whose process falls back writes one `model_fallback_notice` while the run is live: the notice is
/// stored before the substitute's first message and before the run exits.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_run_writes_the_fallback_notice_before_the_substitute_answers()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![fallback_events_script(18, "exit 0")]);
  let stack = fallback_stack(&scripts).await?;
  let process_guard = StackProcessGuard::new(&stack);
  let worker = stack.node("w", None, TaskProfile::Worker, Some(spec("do the work", None))).await?;
  let mut run = work_run(&worker.id, "run-work", None);
  run.model = Some("claude-opus-5-6".to_string());
  register_run(&stack, run, "do the work").await?;
  stack.adapter.launch(&worker.id, "run-work")?;

  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  let log = run_log(&stack, &worker.id, "run-work")?;
  let notices = fallback_notices(&log);
  assert_eq!(notices.len(), 1, "one fallback pair announces once: {log:?}");
  let notice = notices[0];
  assert_eq!(notice["configured_model"], "claude-opus-5-6");
  assert_eq!(notice["served_models"], json!(["claude-opus-4-8"]));
  assert_eq!(notice["reason"], "safeguard refusal (cyber)");
  assert!(notice.get("subagent").is_none());
  let notice_at =
    log.iter().position(|event| event["type"] == event_types::MODEL_FALLBACK_NOTICE).unwrap();
  let first_substitute = log
    .iter()
    .position(|event| {
      event["type"] == "assistant" && event["message"]["model"] == "claude-opus-4-8"
    })
    .context("the substitute answers in the run's stream")?;
  assert!(
    notice_at < first_substitute,
    "the notice is stored before the substitute's first message"
  );
  process_guard.track_all()?;
  Ok(())
}

/// A worker run cancelled while its process still runs keeps the fallback notice the live stream already wrote.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_worker_run_keeps_the_fallback_notice() -> anyhow::Result<()> {
  // The stream ends before its `result` event, so the run stays live until the stop lands.
  let scripts = Scripts::new(vec![fallback_events_script(17, "sleep 300")]);
  let stack = fallback_stack(&scripts).await?;
  let process_guard = StackProcessGuard::new(&stack);
  let worker = stack.node("w", None, TaskProfile::Worker, Some(spec("do the work", None))).await?;
  let mut run = work_run(&worker.id, "run-work", None);
  run.model = Some("claude-opus-5-6".to_string());
  register_run(&stack, run, "do the work").await?;
  stack.adapter.launch(&worker.id, "run-work")?;
  launched_pid(&stack, &worker.id, "run-work").await?;

  settle_until(|| {
    let Ok(log) = run_log(&stack, &worker.id, "run-work") else { return Ok(false) };
    Ok(fallback_notices(&log).len() == 1)
  })
  .await?;

  let requested =
    charliebot_tasks::chat_cancel::stop_live_runs(&stack.features, &worker.id).await?;
  assert_eq!(requested, 1, "the live run takes the stop");
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Interrupted);
  let log = run_log(&stack, &worker.id, "run-work")?;
  assert_eq!(fallback_notices(&log).len(), 1, "the cancelled run keeps its notice: {log:?}");
  process_guard.track_all()?;
  Ok(())
}

/// A follow-up after a changed instruction line resumes its conversation on a type that receives the instructions again,
/// and starts fresh on a type that is not shown to.
#[tokio::test]
#[ignore = "integration"]
async fn a_follow_up_after_a_changed_rule_resumes_only_where_the_type_reloads_instructions()
-> anyhow::Result<()> {
  for (backend_type, resumes) in [(WORKER_RELOAD_BACKEND_TYPE, true), (BACKEND_TYPE, false)] {
    let dir = tempfile::tempdir()?;
    let started = dir.path().join("started");
    let gate = dir.path().join("gate");
    let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
    let held = format!(
      "touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; printf '%s\\n' '{init}'; {}",
      started.display(),
      gate.display(),
      result_script("did the work")
    );
    let scripts = Scripts::new(vec![held, result_script("followed up")]);
    let stack = Stack::start_with(
      vec![scripts.option(BACKEND_ID, backend_type)],
      vec![BACKEND_ID.to_string()],
    )
    .await?;
    stack.write_access_key()?;
    let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
    let worker = stack
      .node(
        "w",
        Some(&manager.id),
        TaskProfile::Worker,
        Some(spec("bump the host cron schedule line", Some(TaskType::QuickEdit))),
      )
      .await?;
    let rule = |text: &str| PatchTask {
      name: None,
      task_parent_id: None,
      profile: None,
      task: None,
      subtree_prompt: None,
      node_prompt: Some(Some(format!("{text}\n"))),
      approver: None,
    };
    stack
      .store()
      .patch_task(&worker.id, rule("first rule line"), TaskCaller::Operator, &*stack.dispatch)
      .await?;
    stack
      .dispatch
      .admit_input(&worker.id, event_types::USER, "Start the work.", "user", json!({}))
      .await?;
    let run1 = launched_run_id(&stack.dispatch.dispatch_pending(&worker.id).await?)?;
    settle_until(|| Ok(started.is_file())).await?;
    stack
      .store()
      .patch_task(&worker.id, rule("changed rule line"), TaskCaller::Operator, &*stack.dispatch)
      .await?;
    stack.dispatch.admit_input(&worker.id, event_types::USER, "Go on.", "user", json!({})).await?;
    std::fs::write(&gate, "")?;
    assert_eq!(stack.wait_terminal(&worker.id, &run1).await?, RunOutcomeKind::Success);
    settle_until(|| Ok(stack.run_ids_of_kind(&worker.id, RunKind::Work)?.len() == 2)).await?;
    let run2 = stack
      .run_ids_of_kind(&worker.id, RunKind::Work)?
      .into_iter()
      .find(|id| *id != run1)
      .expect("checked above");
    assert_eq!(stack.wait_terminal(&worker.id, &run2).await?, RunOutcomeKind::Success);

    let builds = scripts.builds();
    let instructions = builds[1].launch.instructions_content.clone().unwrap_or_default();
    assert!(instructions.contains("changed rule line"), "{backend_type}: {instructions}");
    assert_eq!(
      builds[1].launch.extra_flags == ["--resume", "native-1"],
      resumes,
      "{backend_type}: {:?}",
      builds[1].launch.extra_flags
    );
  }
  Ok(())
}

/// The report outcomes `manager_id` holds, after the node's queued deliveries settle.
async fn settled_outcomes(stack: &Stack, manager_id: &str) -> anyhow::Result<Vec<Value>> {
  settle_until(|| Ok(!stack.child_reports(manager_id)?.is_empty())).await?;
  settle_node(stack, manager_id).await?;
  Ok(stack.child_reports(manager_id)?.iter().map(|report| report["outcome"].clone()).collect())
}

/// How a work run of `declared_stop_case` ends.
#[derive(Clone, Copy, PartialEq)]
enum WorkEnd {
  Live,
  /// Live, with a trigger of the task's own still pending.
  LiveWithTrigger,
  /// The end is recorded and no follow-up ran, so the startup replay delivers it.
  Unreported,
}

async fn declared_stop_case(
  task_type: TaskType,
  end: WorkEnd,
  report: &str,
  expected: &str,
) -> anyhow::Result<()> {
  let scripts = Scripts::new(
    std::iter::once(result_script(report)).chain(vec![result_script("noted"); 3]).collect(),
  );
  let stack = scripted_stack(&scripts).await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("w", Some(&manager.id), TaskProfile::Worker, Some(spec("do the work", Some(task_type))))
    .await?;
  register_run(&stack, work_run(&worker.id, "run-work", None), "do the work").await?;
  if end == WorkEnd::LiveWithTrigger {
    let triggers_dir = stack.store().session_dir(&worker.id).join("triggers");
    std::fs::create_dir_all(&triggers_dir)?;
    let trigger = json!({"id": "pending", "session_id": worker.id, "fire_at": "2030-01-01T00:00:00Z",
      "message": "poll the login", "created_at": "2026-11-19T00:00:00Z", "status": "pending"});
    std::fs::write(triggers_dir.join("pending.json"), trigger.to_string())?;
  }
  if end == WorkEnd::Unreported {
    let run_dir = stack.store().run_dir(&worker.id, "run-work");
    std::fs::create_dir_all(&run_dir)?;
    std::fs::write(run_dir.join(charliebot_store::run_conclusion::REPORT_FILE_NAME), report)?;
    stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
    stack.boot().await?;
  } else {
    stack.adapter.launch(&worker.id, "run-work")?;
    assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);
  }
  let case = format!("{task_type:?} {report}");
  assert_eq!(settled_outcomes(&stack, &manager.id).await?, vec![json!(expected)], "{case}");
  let completed = stack.store().task_state(&worker.id)? == "completed";
  assert_eq!(completed, expected == "completed", "{case}");
  stack.boot().await?;
  assert_eq!(settled_outcomes(&stack, &manager.id).await?, vec![json!(expected)], "replay: {case}");
  Ok(())
}

/// A successful work run that declares a stop reaches its manager as one `blocked` report, for every task type that
/// closes without a review; an ordinary report still completes the task.
#[tokio::test]
#[ignore = "integration"]
async fn a_declared_stop_is_reported_blocked_and_never_closed_completed() -> anyhow::Result<()> {
  for task_type in [TaskType::QuickEdit, TaskType::ScriptRun, TaskType::Verify] {
    // A verify report with no `RESULT:` trailer also cools its backend, which would hold the manager's turn.
    let blocked = "BLOCKED: approve the login\nRESULT: 1 mismatch (0 approval)";
    declared_stop_case(task_type, WorkEnd::Live, blocked, "blocked").await?;
    declared_stop_case(task_type, WorkEnd::Unreported, blocked, "blocked").await?;
    declared_stop_case(task_type, WorkEnd::Live, "Done.\nRESULT: clean", "completed").await?;
  }
  declared_stop_case(TaskType::QuickEdit, WorkEnd::LiveWithTrigger, "BLOCKED: approve", "blocked")
    .await
}
