use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::{CooldownReason, LedgerEntry, QuotaLedger};
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::event_types;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_improve::command::{ImproveState, LoopStatus, Reservation};
use charliebot_improve::sequence::LoopSpec;
use charliebot_improve::{command, landing, register, sequence, user_stop};
use charliebot_services::HookError;
use charliebot_services::backend::ReviewImageReads;
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, Launch, LaunchContext, LaunchRefused, MemberFailure, ResumeStyle,
};
use charliebot_services::sequence::SequenceTree;
use charliebot_services::{Late, RuntimeHooks};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::metadata::{
  SessionMetadata, TaskApprover, TaskProfile, TaskSpec, UtcDateTime,
};
use charliebot_store::run_records::{self, RunDisplayState, RunKind, RunOutcomeKind, SequenceRef};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::write_faults;
use charliebot_store::{CreateTask, RunRecord, StoreResult, TaskCaller};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::execution::RunEndPoint;
use charliebot_tasks::git::{GitWriteTimeoutOverride, git_rev_parse};
use charliebot_tasks::spawner_backends::{self, SubagentRole};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::process_guard::ProcessGroupGuard;
use charliebot_tasks::test_support::recovery_support::{self, Scripts, Stack, SyntheticRepo};
use futures_util::future::BoxFuture;
use std::time::Instant;
use tempfile::TempDir;
use tokio::runtime::Builder;
use tower::ServiceExt;

/// A pool over the empty quota ledger of a fresh home. These sites never record.
fn test_pool() -> BackendPool {
  let home = tempfile::tempdir().unwrap();
  BackendPool::new(
    Arc::new(RuntimeHooks::new()),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  )
}

/// Whether `backend_id` is cooling at now: the pool's option-level read of the quota ledger.
fn cooling(stack: &Stack, backend_id: &str) -> anyhow::Result<bool> {
  let cfg = stack.features.config.get()?;
  let pool = &stack.pool;
  Ok(
    pool
      .selector(&cfg)
      .cooling_until(backend_id, &SelectionContext::new(UtcDateTime::now()))?
      .is_some(),
  )
}

/// The quota ledger's entry of the synthetic `fake` option, read from the harness's home.
fn fake_ledger_entry(harness: &LoopHarness) -> anyhow::Result<LedgerEntry> {
  QuotaLedger::open(&harness.stack.cfg.charliebot_home)
    .active(&QuotaBucketKey::Option { option_id: "fake".to_string() }, UtcDateTime::now())?
    .ok_or_else(|| anyhow::anyhow!("the fake option has no ledger entry"))
}
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use tokio::task::{AbortHandle, JoinHandle};

const SESSION_REQUEST: &str = "improve-port-manager";
const TEST_BACKEND_TYPE: &str = "improve_port_script";
const QUOTA_RESET: &str = "2999-01-01T00:00:00Z";
/// Write-class git limit for the loop tests. It matches the test-build write limit of `charliebot_tasks::git`, and the
/// loop tests set it explicitly so that a `git worktree add` on a loaded host finishes before their first run.
const LOOP_GIT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// A floor that refuses every launch: far above any disk, so each queued run waits.
const LOW_FLOOR_GIB: i64 = 1_000_000_000;

static QUOTA_REJECTED_HOMES: LazyLock<Mutex<HashSet<PathBuf>>> =
  LazyLock::new(|| Mutex::new(HashSet::new()));
static TOKEN_SHORT_REJECTED_HOMES: LazyLock<Mutex<HashSet<(PathBuf, String)>>> =
  LazyLock::new(|| Mutex::new(HashSet::new()));
static GIT_OVERRIDE_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

#[derive(Default)]
struct ParentWakes(Arc<Mutex<Vec<String>>>);

impl DispatchExecutor for ParentWakes {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    let session_id = session_id.to_string();
    let wakes = Arc::clone(&self.0);
    Box::pin(async move {
      wakes.lock().expect("wake list is not poisoned").push(session_id);
      Ok(None)
    })
  }
}

struct QuotaOnceLifecycle;

impl BackendLifecycle for QuotaOnceLifecycle {
  fn place<'a>(
    &'a self,
    context: &'a LaunchContext,
  ) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      if context.option.id == "quota"
        && QUOTA_REJECTED_HOMES
          .lock()
          .expect("quota rejection list is not poisoned")
          .insert(context.cfg.charliebot_home.clone())
      {
        return Err(LaunchRefused {
          message: "Claude account pool exhausted; earliest reset 2999-01-01 00:00 UTC".to_string(),
          failure: MemberFailure::Quota,
          resets_at: Some(UtcDateTime::parse(QUOTA_RESET).expect("the fixed reset time parses")),
        });
      }
      if matches!(context.option.id.as_str(), "short" | "short_again")
        && TOKEN_SHORT_REJECTED_HOMES
          .lock()
          .expect("token-short rejection list is not poisoned")
          .insert((context.cfg.charliebot_home.clone(), context.option.id.clone()))
      {
        return Err(LaunchRefused {
          message: "the round's login has too little access-token life".to_string(),
          failure: MemberFailure::TokenShort,
          resets_at: None,
        });
      }
      Ok(Launch {
        backend_kwargs: Map::new(),
        resume_id: context.held_native_id.clone(),
        prompt: None,
        account_label: None,
        login_record: None,
        private: None,
      })
    })
  }
}

fn register_improve_port(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(recovery_support::scripted_type(
    TEST_BACKEND_TYPE,
    BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: true,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    Some(Arc::new(QuotaOnceLifecycle)),
  ))?;
  let tasks = Late::default();
  *REGISTERED_TASKS.lock().expect("registered tasks cell is not poisoned") = Some(tasks.clone());
  register(registry, &tasks)
}

/// The late cell of the newest registration: the harness fills it once its stack is built, as the wiring does.
static REGISTERED_TASKS: Mutex<Option<Late<TaskRuntime>>> = Mutex::new(None);

fn fill_tasks(stack: &Stack) {
  let cell = REGISTERED_TASKS.lock().expect("registered tasks cell is not poisoned").take();
  cell.expect("the improve package registered").set(Arc::clone(&stack.tasks));
}

struct ControllerTask {
  handle: JoinHandle<()>,
  _abort_on_drop: AbortOnDrop,
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
  fn drop(&mut self) {
    self.0.abort();
  }
}

struct LoopHarness {
  stack: Stack,
  _repo: SyntheticRepo,
  retired: Vec<Stack>,
  manager: SessionMetadata,
  child: SessionMetadata,
  state: ImproveState,
  scripts: Scripts,
  wakes: Arc<Mutex<Vec<String>>>,
  process_guard: ProcessGroupGuard,
  _git_override_guard: AsyncMutexGuard<'static, ()>,
  _write_timeout: GitWriteTimeoutOverride,
}

impl LoopHarness {
  async fn new(
    pool_ids: &[&str],
    extra_ids: &[&str],
    scripts: Vec<String>,
  ) -> anyhow::Result<LoopHarness> {
    LoopHarness::new_with_keyed(pool_ids, extra_ids, scripts, false, 0).await
  }

  /// A loop on a home whose disk floor refuses every launch, so each iteration waits in its queue until the floor is
  /// lowered. The loop's backend is the `fake` option, with the given scripts.
  async fn new_low_disk(scripts: Vec<String>) -> anyhow::Result<LoopHarness> {
    LoopHarness::new_with_keyed(&[], &[], scripts, false, LOW_FLOOR_GIB).await
  }

  /// Restart the server on this loop's home with the disk floor `min_free_disk_gib`: the stack is rebuilt over the
  /// records and facts the earlier stack left. The loop's state names the earlier server's pid, which the restart finds
  /// stale, as a real restart does.
  async fn restart(&mut self, min_free_disk_gib: i64) -> anyhow::Result<()> {
    let mut state =
      command::load_loop_state(&self.stack.cfg, &self.manager.id, self.state.loop_id)?
        .expect("the loop state is on disk");
    state.server_pid = Some(0);
    command::save_loop_state(&self.stack.cfg, &self.manager.id, &state)?;
    let stack = Stack::start_on_home_with_package(
      Arc::clone(&self.stack.home),
      vec![self.scripts.option("fake", TEST_BACKEND_TYPE)],
      Vec::new(),
      min_free_disk_gib,
      ("test.improve_port", register_improve_port),
    )
    .await?;
    stack.dispatch.set_executor(Some(Arc::new(ParentWakes(Arc::clone(&self.wakes)))));
    fill_tasks(&stack);
    // A stopped server's launches end with it.
    charliebot_tasks::recovery::let_go_step(Arc::clone(&self.stack.adapter)).await?;
    stack.boot().await?;
    // The listener is bound: the takeovers start.
    stack.features.services.open_port();
    // The earlier stack lives to the test's end: dropping it kills the agents, which a restart leaves running.
    self.retired.push(std::mem::replace(&mut self.stack, stack));
    Ok(())
  }

  /// A loop whose worker child's task names an improve host, so every run of the loop is a keyed round. The host is a
  /// synthetic name, and the served checkout carries a launcher stub that runs the round on this host.
  async fn new_keyed(
    pool_ids: &[&str],
    extra_ids: &[&str],
    scripts: Vec<String>,
  ) -> anyhow::Result<LoopHarness> {
    LoopHarness::new_with_keyed(pool_ids, extra_ids, scripts, true, 0).await
  }

  async fn new_with_keyed(
    pool_ids: &[&str],
    extra_ids: &[&str],
    scripts: Vec<String>,
    keyed: bool,
    min_free_disk_gib: i64,
  ) -> anyhow::Result<LoopHarness> {
    let git_override_guard = GIT_OVERRIDE_LOCK.lock().await;
    let write_timeout = charliebot_tasks::git::override_git_write_timeout(LOOP_GIT_WRITE_TIMEOUT);
    let scripts = Scripts::new(scripts);
    let mut option_ids = if pool_ids.is_empty() { vec!["fake"] } else { pool_ids.to_vec() };
    for id in extra_ids {
      if !option_ids.contains(id) {
        option_ids.push(id);
      }
    }
    let options = option_ids.iter().map(|id| scripts.option(id, TEST_BACKEND_TYPE)).collect();
    let pool = pool_ids.iter().map(|id| id.to_string()).collect();
    let stack = Stack::start_with_package_min_free_disk_gib(
      options,
      pool,
      min_free_disk_gib,
      ("test.improve_port", register_improve_port),
    )
    .await?;
    fill_tasks(&stack);
    if keyed {
      install_local_improve_launcher(&stack)?;
    }
    stack.write_access_key()?;
    let repo = SyntheticRepo::create()?;
    let manager = stack
      .node(
        SESSION_REQUEST,
        None,
        TaskProfile::Manager,
        Some(TaskSpec {
          goal: "synthetic manager".to_string(),
          repo_path: None,
          base_branch: None,
          task_type: None,
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
      )
      .await?;
    stack
      .store()
      .append_chat_event(
        &manager.id,
        json!({"type": "user", "content": "Take off the improve loop."}),
      )
      .await?;
    let pool_loop = !pool_ids.is_empty();
    let resolved_backend = if pool_loop { "pool" } else { "fake" };
    let resolved_model = if pool_loop { "" } else { "fake-model" };
    let state = command::reserve_loop_state(
      &stack.cfg,
      &manager.id,
      &Reservation {
        goal: "initial goal",
        work_branch: "improve/port-test",
        repo_path: repo.repo.to_str().expect("synthetic repo path is UTF-8"),
        plan: None,
        base_branch: Some("main"),
        merge_back: false,
        resolved_backend,
        resolved_model,
        iterations: 3,
      },
    )?;
    let repo_path = repo.repo.to_str().expect("synthetic repo path is UTF-8");
    let child = if keyed {
      create_keyed_improve_child(
        &stack,
        &manager.id,
        state.loop_id,
        &state.goal,
        Some(repo_path),
        Some("main"),
        state.backend.as_deref(),
      )
      .await?
    } else {
      sequence::create_improve_child(
        stack.store(),
        &manager.id,
        state.loop_id,
        &state.goal,
        Some(repo_path),
        Some("main"),
        state.backend.as_deref(),
      )
      .await?
    };
    let wakes = Arc::new(Mutex::new(Vec::new()));
    stack.dispatch.set_executor(Some(Arc::new(ParentWakes(Arc::clone(&wakes)))));
    Ok(LoopHarness {
      stack,
      _repo: repo,
      retired: Vec::new(),
      manager,
      child,
      state,
      scripts,
      wakes,
      process_guard: ProcessGroupGuard::new(),
      _git_override_guard: git_override_guard,
      _write_timeout: write_timeout,
    })
  }

  fn start_loop(&self, iterations: i64) -> ControllerTask {
    let cfg = Arc::clone(&self.stack.cfg);
    let tree = charliebot_tasks::recovery::sequence_tree(&self.stack.features, &self.stack.adapter)
      .expect("the sequence tree is installed");
    let repo_root = Arc::clone(&self.stack.features.services.repo_root);
    let pool = Arc::clone(&self.stack.pool);
    let adapter = self.stack.adapter.clone();
    let session_id = self.manager.id.clone();
    let child_id = self.child.id.clone();
    let goal = self.state.goal.clone();
    let loop_id = self.state.loop_id;
    // The count the start request records, which a takeover reads.
    let mut state =
      command::require_loop_state(&cfg, &session_id, loop_id).expect("the state reads");
    state.iterations = Some(iterations);
    command::save_loop_state(&cfg, &session_id, &state).expect("the state is written");
    let handle = tokio::spawn(async move {
      let spec =
        LoopSpec { session_id: &session_id, loop_id, iterations, child_id: &child_id, goal: &goal };
      sequence::run_improve_sequence(&spec, &cfg, &tree, &repo_root, &pool, &adapter).await;
    });
    ControllerTask { _abort_on_drop: AbortOnDrop(handle.abort_handle()), handle }
  }

  async fn finish_loop(&self, task: ControllerTask) {
    let ControllerTask { handle, _abort_on_drop } = task;
    let completed = tokio::time::timeout(Duration::from_secs(30), async {
      while !handle.is_finished() {
        self.track_processes();
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      handle.await.expect("the loop controller joins");
    })
    .await;
    drop(_abort_on_drop);
    completed.expect("the loop controller settles within thirty seconds");
    self.track_processes();
  }

  fn track_processes(&self) {
    for run in self.stack.run_records(&self.child.id).expect("the child runs read") {
      if let Some(pid) = run.pid {
        self.process_guard.track(pid);
      }
    }
  }

  fn events(&self, session_id: &str) -> Vec<ChatEvent> {
    self.stack.run_events(session_id).expect("session facts read")
  }

  fn child_reports(&self) -> Vec<Value> {
    self
      .events(&self.manager.id)
      .into_iter()
      .filter(|event| {
        event["type"].as_str() == Some(event_types::CHILD_REPORT)
          && event["child_session_id"].as_str() == Some(self.child.id.as_str())
      })
      .map(|event| event.to_value())
      .collect()
  }

  fn iteration_reports(&self) -> Vec<Value> {
    self
      .child_reports()
      .into_iter()
      .filter(|event| {
        event["summary"]
          .as_str()
          .is_some_and(|summary| summary.starts_with("[Improve loop 1 · iteration "))
      })
      .collect()
  }

  fn final_reports(&self) -> Vec<Value> {
    let closes = child_close_facts(&self.events(&self.child.id));
    self
      .child_reports()
      .into_iter()
      .filter(|report| closes.iter().any(|close| report["child_event_id"] == close["id"]))
      .collect()
  }

  fn wake_count(&self) -> usize {
    self.wakes.lock().expect("wake list is not poisoned").len()
  }
}

/// Replace the served checkout's `dev/` link with a directory whose improve launcher runs the command on this host. A
/// keyed round starts through that launcher, so without the stub the harness would run the real one and reach the
/// improve host.
fn install_local_improve_launcher(stack: &Stack) -> anyhow::Result<()> {
  let checkout = Arc::clone(&stack.features.services.repo_root);
  let dev = checkout.path().join("dev");
  std::fs::remove_file(&dev)?;
  std::fs::create_dir_all(dev.join("improve"))?;
  let launcher = dev.join("improve/remote-launch.sh");
  charliebot_shell_harness::write_executable(&launcher, "#!/bin/sh\nexec \"$@\"\n");
  Ok(())
}

/// The loop's worker child with a task that names an improve host, so each of its runs is a keyed round.
/// `sequence::create_improve_child` records the same node without a host, which is what most loops here use.
async fn create_keyed_improve_child(
  stack: &Stack,
  session_id: &str,
  loop_id: i64,
  goal: &str,
  repo_path: Option<&str>,
  base_branch: Option<&str>,
  backend: Option<&str>,
) -> anyhow::Result<SessionMetadata> {
  let request = CreateTask {
    request_id: sequence::improve_child_request_id(loop_id),
    task_parent_id: Some(session_id.to_string()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec {
      goal: goal.to_string(),
      repo_path: repo_path.map(str::to_string),
      base_branch: base_branch.map(str::to_string),
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("improve-host".to_string()),
      needs_images: false,
      force_push_branch: None,
    }),
    name: Some(format!("Improve loop {loop_id}")),
    backend: backend.map(str::to_string),
    group: None,
    session_id: None,
  };
  stack
    .store()
    .create_task(request, TaskCaller::Agent { session_id: session_id.to_string() }, Map::new())
    .await
    .map_err(anyhow::Error::from)
}

fn event_script(event: &Value, exit_code: i32) -> String {
  format!("printf '%s\\n' '{}'; exit {exit_code}", event)
}

fn child_close_facts(events: &[ChatEvent]) -> Vec<Value> {
  events
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .map(|event| event.to_value())
    .collect()
}

fn run_events_of(harness: &LoopHarness, run_id: &str) -> anyhow::Result<Vec<Value>> {
  let path =
    harness.stack.store().run_dir(&harness.child.id, run_id).join(run_records::RUN_EVENTS_NAME);
  std::fs::read_to_string(path)?
    .lines()
    .filter(|line| !line.is_empty())
    .map(|line| serde_json::from_str(line).map_err(anyhow::Error::from))
    .collect()
}

#[tokio::test]
#[ignore = "integration"]
async fn two_iterations_use_one_child_and_keep_their_run_order() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![
      recovery_support::result_script("first words"),
      recovery_support::result_script("second words"),
    ],
  )
  .await?;

  harness.finish_loop(harness.start_loop(2)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(runs.len(), 2);
  assert!(
    runs.iter().all(|run| run.session_id == harness.child.id && run.kind == RunKind::Iteration)
  );
  assert_eq!(
    runs
      .iter()
      .filter_map(|run| run.sequence_ref.as_ref().map(|seq| seq.position))
      .collect::<Vec<_>>(),
    [1, 2]
  );
  assert_eq!(
    harness.child.id,
    sequence::improve_child_id(&harness.manager.id, harness.state.loop_id)
  );
  assert_eq!(harness.iteration_reports().len(), 2);
  assert_eq!(harness.final_reports().len(), 1);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn the_second_iteration_reads_the_live_goal_file() -> anyhow::Result<()> {
  let home = tempfile::tempdir()?;
  let gate = home.path().join("release-first-iteration");
  let first_script = format!(
    "while [ ! -f '{}' ]; do sleep 0.02; done; {}",
    gate.display(),
    recovery_support::result_script("first words")
  );
  let harness =
    LoopHarness::new(&[], &[], vec![first_script, recovery_support::result_script("second words")])
      .await?;
  let controller = harness.start_loop(2);
  let wait_for_first_run = tokio::time::timeout(Duration::from_secs(10), async {
    loop {
      harness.track_processes();
      if harness
        .stack
        .run_records(&harness.child.id)
        .expect("child runs read")
        .iter()
        .any(|run| run.pid.is_some())
      {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await;
  if let Err(timeout_error) = wait_for_first_run {
    let state =
      command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
    let mut run_diagnostics = Vec::new();
    for run in harness.stack.run_records(&harness.child.id)? {
      let errors: Vec<Value> = run_events_of(&harness, &run.id)?
        .into_iter()
        .filter(|event| event["type"] == event_types::ERROR)
        .collect();
      run_diagnostics.push(format!(
        "run {} (pid={:?}, backend={:?}, worktree={:?}) launch error and error events: {errors:#?}",
        run.id, run.pid, run.backend, run.worktree_path
      ));
    }
    panic!(
      "the first worker process starts: {timeout_error:?}; improve state status={:?} end_error={:?}; iteration runs:\n{}",
      state.status,
      state.end_error,
      if run_diagnostics.is_empty() { "<none>".to_string() } else { run_diagnostics.join("\n") }
    );
  }
  std::fs::write(
    command::loop_goal_path(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id),
    "revised live goal",
  )?;
  std::fs::write(gate, "release")?;
  harness.finish_loop(controller).await;

  let builds = harness.scripts.builds();
  assert_eq!(builds.len(), 2);
  assert!(builds[0].prompt_contains("initial goal"));
  assert!(builds[1].prompt_contains("revised live goal"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn each_pooled_iteration_run_records_the_selected_backend() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &["account-main"],
    &[],
    vec![
      recovery_support::result_script("first words"),
      recovery_support::result_script("second words"),
    ],
  )
  .await?;

  harness.finish_loop(harness.start_loop(2)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(
    runs.iter().map(|run| run.backend.as_deref()).collect::<Vec<_>>(),
    [Some("account-main"), Some("account-main")]
  );
  assert!(runs.iter().all(|run| run.model.as_deref() == Some("account-main-model")));
  assert_eq!(harness.scripts.builds().len(), 2);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_model_and_singleton_pool_select_the_same_improve_iteration_backend() -> anyhow::Result<()>
{
  let model =
    LoopHarness::new(&[], &[], vec![recovery_support::result_script("iteration done")]).await?;
  model.finish_loop(model.start_loop(1)).await;
  let model_runs = model.stack.run_records(&model.child.id)?;
  assert_eq!(model_runs.len(), 1);
  let model_run_backend = model_runs[0].backend.clone();
  let model_child_backend = model.child.backend.clone();
  drop(model);

  let singleton_pool =
    LoopHarness::new(&["fake"], &[], vec![recovery_support::result_script("iteration done")])
      .await?;
  singleton_pool.finish_loop(singleton_pool.start_loop(1)).await;
  let pool_runs = singleton_pool.stack.run_records(&singleton_pool.child.id)?;

  assert_eq!(model_child_backend, "fake");
  assert_eq!(singleton_pool.child.backend, "pool");
  assert_eq!(pool_runs.len(), 1);
  assert_eq!(model_run_backend.as_deref(), Some("fake"));
  assert_eq!(pool_runs[0].backend, model_run_backend);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cooling_model_refuses_an_improve_iteration_with_the_exhaustion_message()
-> anyhow::Result<()> {
  let harness = LoopHarness::new(&[], &[], Vec::new()).await?;
  let features = &harness.stack.features;
  harness.stack.pool.record_member_failure(
    &*features.config.get()?,
    "fake",
    CooldownReason::QuotaError.event_reason(),
    "synthetic quota error",
    None,
  )?;

  harness.finish_loop(harness.start_loop(1)).await;

  assert!(harness.stack.run_records(&harness.child.id)?.is_empty());
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert_eq!(state.status, LoopStatus::Failed);
  assert!(
    state.blocked_reason.as_deref().is_some_and(|reason| reason.contains("- fake: quota_error")),
    "{state:?}"
  );
  assert!(harness.scripts.builds().is_empty());
  drop(harness);

  let pool_harness = LoopHarness::new(&["fake"], &[], Vec::new()).await?;
  let features = &pool_harness.stack.features;
  pool_harness.stack.pool.record_member_failure(
    &*features.config.get()?,
    "fake",
    CooldownReason::QuotaError.event_reason(),
    "synthetic quota error",
    None,
  )?;
  pool_harness.finish_loop(pool_harness.start_loop(1)).await;
  assert!(pool_harness.stack.run_records(&pool_harness.child.id)?.is_empty());
  let state = command::require_loop_state(
    &pool_harness.stack.cfg,
    &pool_harness.manager.id,
    pool_harness.state.loop_id,
  )?;
  assert_eq!(state.status, LoopStatus::Failed);
  assert!(
    state.blocked_reason.as_deref().is_some_and(|reason| reason.contains("- fake: quota_error")),
    "{state:?}"
  );
  assert!(pool_harness.scripts.builds().is_empty());
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_launch_quota_failure_cools_the_only_member_with_its_reset() -> anyhow::Result<()> {
  let harness = LoopHarness::new(&["quota"], &[], Vec::new()).await?;

  harness.finish_loop(harness.start_loop(3)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(runs.len(), 1);
  assert!(runs[0].pid.is_none());
  let run_events = run_events_of(&harness, &runs[0].id)?;
  assert_eq!(
    run_events
      .iter()
      .filter(|event| event["type"] == "error" && event["quota_exhausted"] == true)
      .count(),
    1
  );
  assert!(run_events.iter().any(|event| {
    event["message"]
      .as_str()
      .is_some_and(|text| text.contains("earliest reset") && text.contains("UTC"))
  }));
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert_eq!(state.status, LoopStatus::Failed);
  assert_eq!(state.blocked_iteration, Some(1));
  assert!(
    state
      .blocked_reason
      .as_deref()
      .is_some_and(|reason| reason.starts_with("launch refused with quota exhausted:"))
  );
  assert_eq!(harness.iteration_reports().len(), 0);
  assert_eq!(harness.final_reports().len(), 1);
  assert_eq!(harness.wake_count(), 1);
  assert!(
    harness.final_reports()[0]["summary"]
      .as_str()
      .unwrap()
      .contains("launch refused with quota exhausted:")
  );
  assert!(cooling(&harness.stack, "quota")?, "the spent member is recorded out");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cooling_pool_member_is_followed_by_the_next_member() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &["quota", "next"],
    &[],
    vec![recovery_support::result_script("second words")],
  )
  .await?;

  harness.finish_loop(harness.start_loop(2)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(
    runs.iter().map(|run| run.backend.as_deref()).collect::<Vec<_>>(),
    [Some("quota"), Some("next")]
  );
  assert_eq!(
    run_records::terminal_outcome(&harness.events(&harness.child.id), &runs[0].id)?,
    Some(RunOutcomeKind::Failed)
  );
  assert_eq!(
    run_records::terminal_outcome(&harness.events(&harness.child.id), &runs[1].id)?,
    Some(RunOutcomeKind::Success)
  );
  assert_eq!(
    harness.iteration_reports().iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("failed"), Some("success")]
  );
  assert!(cooling(&harness.stack, "quota")?, "the spent member is recorded out");
  assert!(!cooling(&harness.stack, "next")?, "the member that answered is not recorded out");
  assert_eq!(
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?
      .status,
    LoopStatus::Blocked
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_textual_quota_error_blocks_when_the_next_selection_finds_no_member() -> anyhow::Result<()>
{
  let quota_error = json!({"type": "error", "message": "Budget has been exceeded!"});
  let harness = LoopHarness::new(&["fake"], &[], vec![event_script(&quota_error, 1)]).await?;

  harness.finish_loop(harness.start_loop(3)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(runs.len(), 1);
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert_eq!(state.status, LoopStatus::Failed);
  let final_report = harness.final_reports().remove(0);
  let summary = final_report["summary"].as_str().expect("final report summary is text");
  assert!(
    summary.contains("pool 'pool' has no selectable member:"),
    "final report summary: {summary}"
  );
  assert!(summary.contains("- fake: quota_error, recovers at"), "final report summary: {summary}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_token_short_round_runs_again_on_the_next_member_without_recording_it_out()
-> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &["short", "short_again", "next"],
    &[],
    vec![recovery_support::result_script("second words")],
  )
  .await?;

  harness.finish_loop(harness.start_loop(1)).await;

  // Neither refused attempt starts a round. The retry chain excludes both until the available member runs.
  let runs = harness.stack.run_records(&harness.child.id)?;
  let backends = runs.iter().map(|run| run.backend.as_deref()).collect::<Vec<_>>();
  assert_eq!(backends.len(), 3);
  assert!(
    backends[..2].contains(&Some("short")) && backends[..2].contains(&Some("short_again")),
    "{backends:?}"
  );
  assert_eq!(
    backends[2],
    Some("next"),
    "the retry chain excludes both short-token members: {backends:?}"
  );
  assert_eq!(
    harness.iteration_reports().iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success")]
  );
  assert!(!cooling(&harness.stack, "short")?, "a token shortage records no member out");
  assert!(!cooling(&harness.stack, "short_again")?, "a token shortage records no member out");
  let pool = Arc::clone(&harness.stack.pool);
  let selection = SelectionContext::new(UtcDateTime::now());
  let selected = pool
    .selector(&harness.stack.cfg)
    .select("pool", &selection)?
    .choice
    .map(|choice| choice.slot.option_id);
  assert!(
    selected.as_deref().is_some_and(|member| member == "short" || member == "short_again"),
    "the exclusion ends with this retry chain: {selected:?}"
  );
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert_eq!(state.blocked_iteration, None);
  Ok(())
}

/// A keyed round runs on one member and then loses its forwarded token. That end is a token shortage: the round
/// moves to the pool's next member, and the failed member is not recorded out for other sessions.
#[tokio::test]
#[ignore = "integration"]
async fn a_keyed_round_that_loses_its_token_moves_to_the_next_member_without_recording_it_out()
-> anyhow::Result<()> {
  let lost = json!({
    "type": "result",
    "subtype": "error",
    "is_error": true,
    "api_error_status": 401,
    "result": "Failed to authenticate: OAuth token revoked.",
  });
  let harness = LoopHarness::new_keyed(
    &["lost", "next"],
    &[],
    vec![event_script(&lost, 1), recovery_support::result_script("second words")],
  )
  .await?;

  harness.finish_loop(harness.start_loop(1)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(
    runs.iter().map(|run| run.backend.as_deref()).collect::<Vec<_>>(),
    [Some("lost"), Some("next")],
    "the keyed round fails over to the pool's next member"
  );
  assert_eq!(
    harness.iteration_reports().iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success")]
  );
  assert!(!cooling(&harness.stack, "lost")?, "a lost forwarded token records no member out");
  assert!(!cooling(&harness.stack, "next")?, "the member that answered is not recorded out");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn three_iterations_deliver_reports_and_wake_the_parent_four_times() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![
      recovery_support::result_script("first words"),
      recovery_support::result_script("second words"),
      recovery_support::result_script("third words"),
    ],
  )
  .await?;

  harness.finish_loop(harness.start_loop(3)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  let reports = harness.iteration_reports();
  assert_eq!(runs.len(), 3);
  assert_eq!(reports.len(), 3);
  assert_eq!(harness.final_reports().len(), 1);
  assert_eq!(harness.wake_count(), 4);
  assert_eq!(
    reports.iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success"); 3]
  );
  let reported_run_refs = reports
    .iter()
    .map(|event| event["result_refs"][1].as_str().expect("run result ref is text"))
    .collect::<Vec<_>>();
  let expected_run_refs = runs.iter().map(|run| format!("run:{}", run.id)).collect::<Vec<_>>();
  assert_eq!(reported_run_refs, expected_run_refs.iter().map(String::as_str).collect::<Vec<_>>());
  for iteration in 1..=3 {
    let loop_dir =
      command::loop_dir(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id);
    assert!(command::iteration_report_path(&loop_dir, iteration).is_file());
  }
  let child_events = harness.events(&harness.child.id);
  let closes = child_close_facts(&child_events);
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["request_id"], "improve:1:close");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_report_carries_the_mechanical_header_and_fallback_file() -> anyhow::Result<()>
{
  let harness =
    LoopHarness::new(&[], &[], vec![recovery_support::result_script("worker words")]).await?;

  harness.finish_loop(harness.start_loop(1)).await;

  let report = harness.iteration_reports().remove(0);
  let summary = report["summary"].as_str().expect("the report summary is text");
  assert!(
    summary.starts_with(
      "[Improve loop 1 · iteration 1/1] report_valid=false [invalid: no report file] "
    )
  );
  assert!(summary.contains(" commits_added=0 "));
  assert!(summary.contains(" report="));
  assert!(summary.ends_with("\n\nworker words"));
  let loop_dir = command::loop_dir(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id);
  let fallback = std::fs::read_to_string(command::iteration_report_path(&loop_dir, 1))?;
  assert!(fallback.starts_with("<!-- runner fallback: worker wrote no report -->\n"));
  assert!(fallback.contains("worker words"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_non_quota_failed_iteration_that_called_a_tool_is_reported_and_the_loop_continues()
-> anyhow::Result<()> {
  let call = json!({"type": "tool_use", "name": "Bash", "input": {"command": "true"}});
  let failed =
    json!({"type": "result", "subtype": "success", "result": "the build broke", "is_error": true});
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![
      format!("printf '%s\\n' '{call}'; {}", event_script(&failed, 1)),
      recovery_support::result_script("recovered words"),
    ],
  )
  .await?;

  harness.finish_loop(harness.start_loop(2)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  let reports = harness.iteration_reports();
  assert_eq!(runs.len(), 2);
  assert_eq!(
    reports.iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("failed"), Some("success")]
  );
  assert!(reports[0]["summary"].as_str().unwrap().ends_with("\n\nthe build broke"));
  assert_eq!(
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?
      .status,
    LoopStatus::Blocked
  );
  Ok(())
}

/// A failed round with an unknown error and no tool call.
fn dead_script() -> String {
  let failed =
    json!({"type": "result", "subtype": "error", "result": "the launcher broke", "is_error": true});
  event_script(&failed, 1)
}

#[tokio::test]
#[ignore = "integration"]
async fn a_dead_iteration_ends_the_loop_with_its_error_text() -> anyhow::Result<()> {
  let harness = LoopHarness::new(&[], &[], vec![dead_script()]).await?;

  harness.finish_loop(harness.start_loop(3)).await;

  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1);
  let final_report = harness.final_reports().remove(0);
  let summary = final_report["summary"].as_str().expect("final report summary is text");
  assert!(summary.contains("the launcher broke"), "final report summary: {summary}");
  assert_eq!(
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?
      .status,
    LoopStatus::Failed
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_dead_iteration_runs_again_on_the_next_member_and_the_loop_goes_on() -> anyhow::Result<()>
{
  let harness = LoopHarness::new(
    &["dies", "next"],
    &[],
    vec![dead_script(), recovery_support::result_script("second words")],
  )
  .await?;

  harness.finish_loop(harness.start_loop(1)).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(
    runs.iter().map(|run| run.backend.as_deref()).collect::<Vec<_>>(),
    [Some("dies"), Some("next")]
  );
  assert_eq!(
    harness.iteration_reports().iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success")]
  );
  assert_eq!(
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?
      .blocked_iteration,
    None
  );
  Ok(())
}

/// A restart that loses a round before its first tool call leaves the loop going: the round did not die on its own.
#[tokio::test]
#[ignore = "integration"]
async fn a_round_lost_across_a_restart_before_its_first_tool_call_is_not_dead() -> anyhow::Result<()>
{
  let mut harness = LoopHarness::new(
    &[],
    &[],
    vec![holding_iteration(), recovery_support::result_script("second words")],
  )
  .await?;
  let task = harness.start_loop(2);
  let (_, pid) = first_iteration_with_pid(&harness).await?;
  drop(task);
  harness.restart(0).await?;
  // SAFETY: a negative pid addresses the process group that the scripted run leads, and no other group.
  unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
  recovery_support::settle_until(|| Ok(!harness.final_reports().is_empty())).await?;
  harness.track_processes();

  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 2);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_textual_quota_error_without_an_adapter_failure_records_the_iteration_reason()
-> anyhow::Result<()> {
  // The worker's transcript names the quota, but no launch refusal or worker quota error reached the adapter: the
  // record must not claim a quota failure the run never reported.
  let quota_text = json!({"type": "assistant_error", "content": "quota exceeded for this model"});
  let harness = LoopHarness::new(&["fake"], &[], vec![event_script(&quota_text, 1)]).await?;

  harness.finish_loop(harness.start_loop(3)).await;

  let entry = fake_ledger_entry(&harness)?;
  assert_eq!(entry.reason.event_reason(), "iteration_failure", "{entry:?}");
  assert!(entry.detail.contains("quota exceeded"), "{}", entry.detail);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_refused_iteration_is_recorded_with_the_refusal_reason() -> anyhow::Result<()> {
  let refused = json!({
    "type": "result",
    "subtype": "error",
    "is_error": true,
    "api_error_status": 401,
    "result": "Failed to authenticate. API Error: 401 Not allowed to access model due to tags configuration.",
  });
  let harness = LoopHarness::new(&["fake"], &[], vec![event_script(&refused, 1)]).await?;

  harness.finish_loop(harness.start_loop(3)).await;

  let entry = fake_ledger_entry(&harness)?;
  assert_eq!(entry.reason.event_reason(), "access_refused", "{entry:?}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn replaying_an_iteration_report_is_idempotent() -> anyhow::Result<()> {
  let harness =
    LoopHarness::new(&[], &[], vec![recovery_support::result_script("first words")]).await?;

  harness.finish_loop(harness.start_loop(1)).await;

  let reports = harness.iteration_reports();
  assert_eq!(reports.len(), 1);
  let original = reports[0].clone();
  let wake_count = harness.wake_count();
  let event_count = harness.events(&harness.manager.id).len();
  let refs = original["result_refs"]
    .as_array()
    .expect("result refs are an array")
    .iter()
    .map(|value| value.as_str().expect("result ref is text").to_string())
    .collect::<Vec<_>>();
  let (replayed, created) = harness
    .stack
    .dispatch
    .deliver_child_report(
      &harness.child.id,
      json!({"id": original["child_event_id"]}).into(),
      original["outcome"].as_str().expect("outcome is text"),
      original["summary"].as_str().expect("summary is text"),
      Some(&refs),
      Some(&harness.manager.id),
    )
    .await?;

  assert!(!created);
  assert_eq!(replayed["id"], CompactValue::from(original["id"].clone()));
  assert_eq!(harness.events(&harness.manager.id).len(), event_count);
  assert_eq!(harness.wake_count(), wake_count);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn improve_controller_keeps_base_registry_lookups_and_skips_run_replay() -> anyhow::Result<()>
{
  let harness = LoopHarness::new(&[], &[], Vec::new()).await?;
  let controller = harness
    .stack
    .features
    .hooks
    .sequence_controllers()
    .find(|controller| controller.sequence_kind() == sequence::SEQUENCE_KIND)
    .expect("the improve controller is registered");
  assert_eq!(controller.sequence_kind(), "improve");
  assert!(controller.binding(&harness.manager.id).is_none());
  assert!(!controller.owns_session(&harness.manager));
  assert!(
    controller
      .listing_fields(std::slice::from_ref(&harness.manager.id), UtcDateTime::now())
      .is_empty()
  );
  assert!(harness.stack.features.hooks.binding_for(&harness.manager.id)?.is_none());

  let controller_ids = [harness.manager.id.clone()];
  let mut base_listing = HashMap::from([(harness.manager.id.clone(), Map::new())]);
  let bases = harness
    .stack
    .features
    .hooks
    .sequence_controllers()
    .filter(|base| base.sequence_kind() != "improve");
  for base in bases {
    for (session_id, fields) in base.listing_fields(&controller_ids, UtcDateTime::now()) {
      base_listing.entry(session_id).or_default().extend(fields);
    }
  }
  assert_eq!(
    harness.stack.features.hooks.sequence_listing_fields(&controller_ids, UtcDateTime::now()),
    base_listing
  );

  let run =
    recovery_support::synthetic_run(&harness.child.id, "synthetic-improve-run", RunKind::Iteration);
  let mut run = run;
  run.sequence_ref = Some(SequenceRef {
    kind: sequence::SEQUENCE_KIND.to_string(),
    owner_ref: sequence::loop_owner_ref(
      &harness.stack.cfg,
      &harness.manager.id,
      harness.state.loop_id,
    ),
    position: 1,
  });
  let run = harness.stack.register(run).await?;
  let tree =
    charliebot_tasks::recovery::sequence_tree(&harness.stack.features, &harness.stack.adapter)?;
  assert!(!controller.recover_run(&harness.child.id, &run, None, &tree).await?);
  assert!(harness.stack.store().task_state(&harness.child.id)? == "open");
  assert!(child_close_facts(&harness.events(&harness.child.id)).is_empty());
  let stored = harness
    .stack
    .store()
    .read_run_sync(&harness.child.id, &run.id)?
    .expect("the run is registered");
  assert!(stored.pid.is_none());
  assert!(tree.terminal_outcome_of(&harness.child.id, &run.id).await?.is_none());
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn improve_children_keep_the_requested_or_session_backend() -> anyhow::Result<()> {
  let explicit = LoopHarness::new(&["fake"], &["other"], Vec::new()).await?;
  let subagent = spawner_backends::resolve_requested_subagent_backend_model(
    &explicit.stack.cfg,
    explicit.stack.store(),
    &explicit.manager.id,
    Some("other"),
    SubagentRole::Improve,
    &test_pool(),
    None,
    false,
  )
  .await?;
  assert_eq!(subagent.session_backend, "other");
  assert_eq!(subagent.model.as_deref(), Some("other-model"));
  let backend = subagent.session_backend;
  let explicit_child = sequence::create_improve_child(
    explicit.stack.store(),
    &explicit.manager.id,
    explicit.state.loop_id + 1,
    "another goal",
    None,
    None,
    Some(&backend),
  )
  .await?;
  assert_eq!(explicit_child.backend, "other");
  drop(explicit);

  let inherited = LoopHarness::new(&[], &[], Vec::new()).await?;
  let subagent = spawner_backends::resolve_requested_subagent_backend_model(
    &inherited.stack.cfg,
    inherited.stack.store(),
    &inherited.manager.id,
    None,
    SubagentRole::Improve,
    &test_pool(),
    None,
    false,
  )
  .await?;
  assert_eq!(subagent.session_backend, "fake");
  assert_eq!(subagent.model.as_deref(), Some("fake-model"));
  let backend = subagent.session_backend;
  let inherited_child = sequence::create_improve_child(
    inherited.stack.store(),
    &inherited.manager.id,
    inherited.state.loop_id + 1,
    "another goal",
    None,
    None,
    Some(&backend),
  )
  .await?;
  assert_eq!(inherited_child.backend, "fake");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_loads_a_legacy_failed_state_without_end_error() -> anyhow::Result<()> {
  let harness = LoopHarness::new(&[], &[], Vec::new()).await?;
  let loop_id = harness.state.loop_id;
  let mut state = harness.state.clone();
  state.status = LoopStatus::Failed;
  state.server_pid = Some(0);
  state.end_error = None;
  command::save_loop_state(&harness.stack.cfg, &harness.manager.id, &state)?;
  command::clear_active_loop_lock(&harness.stack.cfg, &harness.manager.id)?;
  let state_path =
    command::loop_dir(&harness.stack.cfg, &harness.manager.id, loop_id).join(command::STATE_FILE);
  let mut legacy = serde_json::to_value(&state)?;
  legacy.as_object_mut().expect("state serializes as an object").remove("end_error");
  std::fs::write(&state_path, serde_json::to_vec(&legacy)?)?;
  assert!(
    command::load_loop_state(&harness.stack.cfg, &harness.manager.id, loop_id)?
      .unwrap()
      .end_error
      .is_none()
  );

  let child_dir = command::loop_dir(&harness.stack.cfg, &harness.manager.id, loop_id);
  for (position, text) in [(1, "first report"), (2, "second report")] {
    let mut run = recovery_support::synthetic_run(
      &harness.child.id,
      &format!("legacy-iteration-{position}"),
      RunKind::Iteration,
    );
    run.sequence_ref = Some(SequenceRef {
      kind: sequence::SEQUENCE_KIND.to_string(),
      owner_ref: sequence::loop_owner_ref(&harness.stack.cfg, &harness.manager.id, loop_id),
      position,
    });
    let run = harness.stack.register(run).await?;
    harness.stack.record_terminal(&harness.child.id, &run.id, RunOutcomeKind::Success).await?;
    let report_path = command::iteration_report_path(&child_dir, position);
    std::fs::write(report_path, format!("## Iter {position}\n\n{text}\n"))?;
  }

  harness.stack.boot().await?;

  assert_eq!(harness.stack.store().task_state(&harness.child.id)?, "cancelled");
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  let report = harness.final_reports().remove(0);
  assert_eq!(report["outcome"], "failed");
  assert!(
    report["summary"]
      .as_str()
      .unwrap()
      .starts_with("[Improve loop 1] Improve loop failed.\n\nIteration summaries:")
  );
  assert!(report["summary"].as_str().unwrap().contains("first report"));
  assert!(report["summary"].as_str().unwrap().contains("second report"));
  Ok(())
}

struct GitOverrideGuard;

impl Drop for GitOverrideGuard {
  fn drop(&mut self) {
    charliebot_core::git::clear_git_program_override();
  }
}

fn install_git_script(script: &str) -> GitOverrideGuard {
  charliebot_core::git::set_git_program_override("/bin/sh", &["-c", script]);
  GitOverrideGuard
}

#[tokio::test]
#[ignore = "integration"]
async fn a_rejected_fast_forward_names_the_branch_that_was_pushed() {
  let _lock = GIT_OVERRIDE_LOCK.lock().await;
  let _override = install_git_script(
    "case \"$2\" in *:*) printf '%s\\n' 'rejected: non-fast-forward' >&2; exit 1 ;; *) exit 0 ;; esac",
  );
  let repo = tempfile::tempdir().expect("temporary repo path");

  let landing = landing::land_work_branch_after_loop(
    repo.path(),
    "improve/test",
    "main",
    true,
    false,
    1,
    "session",
  )
  .await;

  assert_eq!(
    landing.end_error.as_deref(),
    Some(
      "The fast-forward landing onto main failed (rejected: non-fast-forward); the work branch was pushed to origin."
    )
  );
  assert_eq!(landing.merge_result.as_ref().unwrap()["merged"], false);
  assert_eq!(landing.merge_result.as_ref().unwrap()["work_branch"], "improve/test");
}

#[tokio::test]
#[ignore = "integration"]
async fn two_rejected_landing_pushes_name_the_branch_push_error() {
  let _lock = GIT_OVERRIDE_LOCK.lock().await;
  let script = "case \"$2\" in *:*) printf '%s\\n' 'rejected: non-fast-forward' >&2 ;; *) printf '%s\\n' 'auth expired' >&2 ;; esac; exit 1";
  let _override = install_git_script(script);
  let repo = tempfile::tempdir().expect("temporary repo path");

  let landing = landing::land_work_branch_after_loop(
    repo.path(),
    "improve/test",
    "main",
    true,
    false,
    1,
    "session",
  )
  .await;

  assert_eq!(
    landing.end_error.as_deref(),
    Some(
      "The fast-forward landing onto main failed (rejected: non-fast-forward); pushing the work branch to origin also failed (auth expired)."
    )
  );
  assert_eq!(landing.merge_result.as_ref().unwrap()["merged"], false);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_best_effort_branch_push_failure_is_reported_without_merge_back() {
  let _lock = GIT_OVERRIDE_LOCK.lock().await;
  let _override = install_git_script("printf '%s\\n' 'auth expired' >&2; exit 1");
  let repo = tempfile::tempdir().expect("temporary repo path");

  let landing = landing::land_work_branch_after_loop(
    repo.path(),
    "improve/test",
    "main",
    false,
    false,
    1,
    "session",
  )
  .await;

  assert_eq!(
    landing.end_error.as_deref(),
    Some("Pushing the work branch to origin failed (auth expired).")
  );
  assert!(landing.merge_result.is_none());
}

/// Acceptance ①: `improve` with an explicit pool id keeps the pool id on the loop's child and launches its iteration
/// run on the member the pool selects.
#[tokio::test]
#[ignore = "integration"]
async fn an_improve_request_naming_a_pool_launches_on_its_member() -> anyhow::Result<()> {
  let _git_override = GIT_OVERRIDE_LOCK.lock().await;
  let _write_timeout = charliebot_tasks::git::override_git_write_timeout(LOOP_GIT_WRITE_TIMEOUT);
  let scripts = Scripts::new(vec![recovery_support::result_script("iteration done")]);
  let options =
    ["member-a", "member-b"].iter().map(|id| scripts.option(id, TEST_BACKEND_TYPE)).collect();
  let stack = Stack::start_with_package(
    options,
    vec!["member-a".to_string(), "member-b".to_string()],
    ("test.improve_port", register_improve_port),
  )
  .await?;
  stack.write_access_key()?;
  let repo = SyntheticRepo::create()?;
  let manager = stack
    .node(
      SESSION_REQUEST,
      None,
      TaskProfile::Manager,
      Some(TaskSpec {
        goal: "synthetic manager".to_string(),
        repo_path: None,
        base_branch: None,
        task_type: None,
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: None,
        needs_images: false,
        force_push_branch: None,
      }),
    )
    .await?;
  stack
    .store()
    .append_chat_event(
      &manager.id,
      json!({"type": "user", "content": "Take off the improve loop."}),
    )
    .await?;
  stack.dispatch.set_executor(Some(Arc::new(ParentWakes(Arc::new(Mutex::new(Vec::new()))))));

  let body = json!({
    "session_id": manager.id,
    "repo_path": repo.repo.to_str().expect("synthetic repo path is UTF-8"),
    "base_branch": "main",
    "goal": "optimize",
    "iterations": 1,
    "backend": recovery_support::DECLARED_POOL_ID,
  });
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/improve")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))?;
  let response = charliebot_improve::api::routes(&stack.tasks).oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK, "the improve route accepts a pool id");
  let started: Value =
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
  let child_id =
    started["child_session_id"].as_str().expect("the route returns its child").to_string();
  let child = stack.store().require_session(&child_id).await?;
  assert_eq!(
    child.backend,
    recovery_support::DECLARED_POOL_ID,
    "the child keeps the pool id the request named"
  );

  let guard = ProcessGroupGuard::new();
  let deadline = Instant::now() + Duration::from_secs(30);
  let launched = loop {
    let runs = stack.run_records(&child_id)?;
    if let Some(run) = runs.first() {
      if let Some(pid) = run.pid {
        guard.track(pid);
      }
      let launch = stack
        .store()
        .run_dir(&child_id, &run.id)
        .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);
      if launch.is_file() {
        break run.clone();
      }
    }
    anyhow::ensure!(Instant::now() < deadline, "the iteration run launches");
    tokio::time::sleep(Duration::from_millis(10)).await;
  };
  assert_eq!(
    launched.backend.as_deref(),
    Some("member-a"),
    "the pool selects the iteration's member, and the run records it"
  );
  assert_eq!(launched.model.as_deref(), Some("member-a-model"));

  while command::find_running_loop(&stack.cfg, &manager.id)?.is_some() {
    anyhow::ensure!(Instant::now() < deadline, "the loop settles within thirty seconds");
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  Ok(())
}

/// The run of the loop's iteration that the low-disk check held, once the loop reaches its hold.
async fn held_iteration(harness: &LoopHarness) -> anyhow::Result<String> {
  let child = harness.child.id.clone();
  let mut held = Vec::new();
  recovery_support::settle_until(|| {
    held = harness
      .stack
      .adapter
      .held_runs()
      .into_iter()
      .filter(|(session, _)| *session == child)
      .map(|(_, run)| run)
      .collect();
    Ok(!held.is_empty())
  })
  .await?;
  Ok(held.remove(0))
}

/// The backend builds of one iteration run, counted by its run directory.
fn builds_of_run(harness: &LoopHarness, run_id: &str) -> usize {
  let run_dir = harness.stack.store().run_dir(&harness.child.id, run_id);
  harness
    .scripts
    .builds()
    .iter()
    .filter(|build| build.launch.log_dir.as_deref() == Some(run_dir.as_path()))
    .count()
}

/// Whether the loop's child carries a fact of `event_type`.
fn child_has_event(harness: &LoopHarness, event_type: &str) -> bool {
  harness.events(&harness.child.id).iter().any(|event| event["type"].as_str() == Some(event_type))
}

fn loop_status(harness: &LoopHarness) -> anyhow::Result<LoopStatus> {
  let state =
    command::load_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?
      .expect("the loop state is on disk");
  Ok(state.status)
}

/// A held iteration waits in its queue: no stop request, no withheld fact, no build, and its child stays open. Once the
/// floor is lowered, the held-run pass starts it once, and the loop goes on with its next iteration.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_iteration_starts_once_when_space_returns_and_the_loop_continues()
-> anyhow::Result<()> {
  let harness = LoopHarness::new_low_disk(vec![
    recovery_support::result_script("first words"),
    recovery_support::result_script("second words"),
  ])
  .await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  let run = harness
    .stack
    .store()
    .read_run_sync(&harness.child.id, &run_id)?
    .expect("the held iteration is recorded");
  assert!(
    run.pid.is_none() && run.held_since.is_some(),
    "a held iteration has no process and a first hold time"
  );
  assert_eq!(
    harness.stack.store().run_display_state(&harness.child.id, &run_id)?,
    RunDisplayState::Queued
  );
  assert_eq!(harness.stack.store().task_state(&harness.child.id)?, "open");
  assert!(!child_has_event(&harness, event_types::RUN_STOP_REQUESTED));
  assert!(!child_has_event(&harness, event_types::RUN_LAUNCH_WITHHELD));
  assert_eq!(builds_of_run(&harness, &run_id), 0);
  assert!(harness.iteration_reports().is_empty());
  assert_eq!(loop_status(&harness)?, LoopStatus::Running);

  harness.stack.set_min_free_disk_gib(0)?;
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(
    runs
      .iter()
      .filter_map(|run| run.sequence_ref.as_ref().map(|seq| seq.position))
      .collect::<Vec<_>>(),
    [1, 2],
    "the loop goes on with its next iteration, and the held iteration is not counted twice"
  );
  assert_eq!(builds_of_run(&harness, &run_id), 1, "the held iteration starts once");
  assert_eq!(harness.iteration_reports().len(), 2);
  assert_eq!(harness.final_reports().len(), 1);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert!(!child_has_event(&harness, event_types::RUN_LAUNCH_WITHHELD));
  Ok(())
}

/// A user's stop of the loop while its iteration is held ends the loop as stopped: the held-run pass releases the
/// iteration without a build, the loop starts no second iteration, and the child closes.
#[tokio::test]
#[ignore = "integration"]
async fn a_user_stop_of_a_held_iteration_ends_the_loop_as_stopped() -> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  let stopped =
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?;
  assert!(stopped, "the user's stop finds the running loop");
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    builds_of_run(&harness, &run_id),
    0,
    "the stopped iteration never reaches its backend"
  );
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1, "no second iteration starts");
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// A script whose iteration holds its process until a signal ends it, after its session id is on
/// record.
fn holding_iteration() -> String {
  holding_iteration_for(30)
}

/// Sends SIGTERM to a run's process group from outside CharlieBot, as a stray signal does.
fn sigterm_from_outside(pid: u32) {
  // SAFETY: a negative pid addresses the process group that the scripted run leads, and no other
  // group.
  unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
}

/// Waits until a run of the loop's child has its process, then returns the run id and the
/// process's pid.
async fn first_iteration_with_pid(harness: &LoopHarness) -> anyhow::Result<(String, u32)> {
  let child = harness.child.id.clone();
  let mut found = None;
  recovery_support::settle_until(|| {
    found = harness
      .stack
      .run_records(&child)?
      .into_iter()
      .find_map(|run| run.pid.map(|pid| (run.id, pid)));
    Ok(found.is_some())
  })
  .await?;
  Ok(found.expect("an iteration records its pid"))
}

/// Waits until the stop of `stopped` has started its continuation, and returns the continuation's
/// run id and pid.
async fn continuation_with_pid(
  harness: &LoopHarness,
  stopped: &str,
) -> anyhow::Result<(String, u32)> {
  let child = harness.child.id.clone();
  let mut found = None;
  recovery_support::settle_until(|| {
    found = harness
      .stack
      .run_records(&child)?
      .into_iter()
      .find(|run| run.retry_of_run_id.as_deref() == Some(stopped))
      .and_then(|run| run.pid.map(|pid| (run.id, pid)));
    Ok(found.is_some())
  })
  .await?;
  Ok(found.expect("the stopped iteration has a continuation with a pid"))
}

/// An iteration that an outside SIGTERM ends continues once in the same loop: the loop awaits the
/// continuation and judges it as the iteration, so the loop counts one iteration and ends through
/// its own end, not the stop.
#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_an_outside_sigterm_ends_continues_once_and_the_loop_stays_open()
-> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![holding_iteration(), recovery_support::result_script("continued words")],
  )
  .await?;
  let task = harness.start_loop(1);
  let (stopped, pid) = first_iteration_with_pid(&harness).await?;
  sigterm_from_outside(pid);
  let (continuation, _) = continuation_with_pid(&harness, &stopped).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    harness.stack.run_records(&harness.child.id)?.len(),
    2,
    "one continuation, no second iteration"
  );
  assert_eq!(harness.scripts.builds().len(), 2, "the continuation is the second build");
  let reports = harness.iteration_reports();
  assert_eq!(
    reports.iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success")],
    "the continuation's outcome is the iteration's"
  );
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert!(
    matches!(state.status, LoopStatus::Blocked | LoopStatus::Completed),
    "{:?}",
    state.status
  );
  assert_eq!(harness.final_reports().len(), 1);
  assert!(harness.stack.run_records(&harness.child.id)?.iter().any(|run| run.id == continuation));
  Ok(())
}

/// A second outside SIGTERM of a continued iteration closes the loop as failed, and the loop
/// reports that it ended.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_outside_sigterm_of_a_continued_iteration_closes_the_loop() -> anyhow::Result<()> {
  let harness = LoopHarness::new(&[], &[], vec![holding_iteration(), holding_iteration()]).await?;
  let task = harness.start_loop(2);
  let (stopped, first) = first_iteration_with_pid(&harness).await?;
  sigterm_from_outside(first);
  let (continuation, second) = continuation_with_pid(&harness, &stopped).await?;
  sigterm_from_outside(second);
  harness.finish_loop(task).await;

  assert_eq!(
    harness.stack.run_records(&harness.child.id)?.len(),
    2,
    "a continuation is never continued again"
  );
  assert_eq!(harness.scripts.builds().len(), 2);
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert_eq!(state.status, LoopStatus::Failed);
  assert_eq!(state.blocked_iteration, Some(1));
  assert!(
    harness.iteration_reports().is_empty(),
    "the blocked iteration reports through the loop's final report"
  );
  assert_eq!(harness.final_reports().len(), 1);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert!(harness.stack.run_records(&harness.child.id)?.iter().any(|run| run.id == continuation));
  Ok(())
}

/// A script whose iteration holds its process for `seconds` after its session id is on record.
fn holding_iteration_for(seconds: u32) -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-iteration"});
  format!("printf '%s\\n' '{init}'; sleep {seconds}")
}

/// Backdates a run's launch to before the pinned boot, the record a launch of the boot before the
/// reboot leaves after the next boot.
fn backdate_run_start(harness: &LoopHarness, run_id: &str) -> anyhow::Result<()> {
  let path = harness.stack.store().run_metadata_path(&harness.child.id, run_id);
  let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
  record["started_at"] = Value::String("2019-06-01T00:00:00Z".to_string());
  std::fs::write(&path, serde_json::to_string(&record)?)?;
  Ok(())
}

/// Sends SIGKILL to a run's process group, as the host's reboot ends every process of the boot.
fn kill_from_outside(pid: u32) {
  // SAFETY: a negative pid addresses the process group that the scripted run leads, and no other
  // group.
  unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
}

/// An iteration whose process the host's reboot cut continues once in the same loop: the drain
/// records the unseen end, the continuation runs as the iteration, and the loop stays open. The
/// pinned boot time of the test seam stands in for the reboot; the iteration's record is
/// backdated before it, which is how a launch of the boot before the reboot reads after the next
/// boot. The drain's liveness verdict reads the record, so the process is killed only after the
/// drain recorded the run's end, as the reboot's kill came before the next boot's drain.
#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_a_reboot_cut_continues_once_and_the_loop_stays_open() -> anyhow::Result<()> {
  charliebot_core::proc_identity::set_host_boot_time_override(
    UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the pinned boot parses").into_inner(),
  );
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![holding_iteration(), recovery_support::result_script("continued words")],
  )
  .await?;
  let task = harness.start_loop(1);
  let (stopped, pid) = first_iteration_with_pid(&harness).await?;
  backdate_run_start(&harness, &stopped)?;
  harness.stack.node_pass(&harness.child.id).await?;
  harness.stack.wait_terminal(&harness.child.id, &stopped).await?;
  kill_from_outside(pid);
  let (continuation, _) = continuation_with_pid(&harness, &stopped).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    harness.stack.run_records(&harness.child.id)?.len(),
    2,
    "one continuation, no second iteration"
  );
  assert_eq!(harness.scripts.builds().len(), 2, "the continuation is the second build");
  let reports = harness.iteration_reports();
  assert_eq!(
    reports.iter().map(|event| event["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("success")],
    "the continuation's outcome is the iteration's"
  );
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  assert!(
    matches!(state.status, LoopStatus::Blocked | LoopStatus::Completed),
    "{:?}",
    state.status
  );
  assert_eq!(harness.final_reports().len(), 1);
  assert!(harness.stack.run_records(&harness.child.id)?.iter().any(|run| run.id == continuation));
  Ok(())
}

/// A user's stop of the loop while its iteration runs ends the loop as stopped, and the
/// iteration's outside SIGTERM that follows starts no continuation: no second build starts.
#[tokio::test]
#[ignore = "integration"]
async fn a_loop_stop_of_a_running_iteration_starts_no_continuation() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![holding_iteration(), recovery_support::result_script("never words")],
  )
  .await?;
  let task = harness.start_loop(1);
  let (_, pid) = first_iteration_with_pid(&harness).await?;
  let stopped =
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?;
  assert!(stopped, "the user's stop finds the running loop");
  sigterm_from_outside(pid);
  harness.finish_loop(task).await;

  assert_eq!(harness.scripts.builds().len(), 1, "the stopped loop starts no continuation build");
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// A user's loop stop that lands after a running iteration's finish and before its continuation
/// exists reaches the SIGTERM-ended iteration: the loop starts no continuation build, and it reads
/// as stopped.
#[tokio::test]
#[ignore = "integration"]
async fn a_loop_stop_after_an_iterations_finish_starts_no_continuation() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![holding_iteration(), recovery_support::result_script("never words")],
  )
  .await?;
  let task = harness.start_loop(1);
  let (run_id, pid) = first_iteration_with_pid(&harness).await?;
  let gate = harness.stack.adapter.hold_run_end_for_test(&run_id, RunEndPoint::AfterFinish);
  sigterm_from_outside(pid);
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  let stopped =
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?;
  assert!(stopped, "the user's stop finds the running loop, whose iteration has finished");
  gate.released.notify_one();
  harness.finish_loop(task).await;

  let continuations = harness
    .stack
    .run_records(&harness.child.id)?
    .into_iter()
    .filter(|run| run.retry_of_run_id.as_deref() == Some(run_id.as_str()))
    .count();
  assert_eq!(continuations, 0, "a stop after the finish creates no continuation record");
  assert_eq!(harness.scripts.builds().len(), 1, "the stopped loop starts no continuation build");
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// An iteration that becomes held after the stop's first pass, and before the loop saves Stopped, ends with the loop: the
/// second pass stops it, so the held-run pass starts no build. The test runs the stop's passes in their order and holds
/// the iteration between the first pass and the save.
#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_held_between_the_stop_passes_ends_with_the_loop() -> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  let manager = harness.manager.id.clone();
  let loop_id = harness.state.loop_id;
  let store = harness.stack.store();
  // The first pass finds no iteration yet, so the iteration below becomes held after it.
  user_stop::stop_held_iterations(store, &manager, loop_id).await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  let running = command::find_running_loop(&harness.stack.cfg, &manager)?.expect("the loop runs");
  command::mark_loop_stopped(&harness.stack.cfg, &manager, running)?;
  user_stop::stop_unlaunched_iterations(store, &manager, loop_id).await?;
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    builds_of_run(&harness, &run_id),
    0,
    "the iteration held after the first pass never reaches its backend"
  );
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1, "no second iteration starts");
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  Ok(())
}

/// A user's stop whose stop of the held iteration fails leaves the loop running, so the loop never reads as stopped
/// while its iteration can still start. The retried stop ends the loop as stopped, and the held iteration never builds,
/// even when the space returns.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_stop_of_a_held_iteration_leaves_the_loop_running_and_its_retry_starts_no_build()
-> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  let fault = write_faults::inject_chat_append_fault(
    harness.stack.store(),
    event_types::RUN_STOP_REQUESTED,
    &[harness.child.id.as_str()],
    1,
    libc::EIO,
  );
  let stop =
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id).await;
  drop(fault);
  assert!(stop.is_err(), "the held iteration's stop fails, and the user's stop reports it");
  assert_eq!(loop_status(&harness)?, LoopStatus::Running, "a failed stop leaves the loop running");
  assert!(
    !child_has_event(&harness, event_types::RUN_STOP_REQUESTED),
    "the failed stop wrote no fact"
  );

  assert!(
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?,
    "the retried stop finds the still-running loop"
  );
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    builds_of_run(&harness, &run_id),
    0,
    "the stopped held iteration never reaches its backend"
  );
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1, "no second iteration starts");
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// A run-level stop of a held iteration ends it as it ends a queued iteration: the loop is blocked, its child closes,
/// and the parent is woken.
#[tokio::test]
#[ignore = "integration"]
async fn a_run_stop_of_a_held_iteration_blocks_the_loop_and_closes_its_child() -> anyhow::Result<()>
{
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  harness
    .stack
    .store()
    .request_stop(&harness.child.id, &run_id, "manager stopped the iteration")
    .await?;
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  assert_eq!(builds_of_run(&harness, &run_id), 0);
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1, "no second iteration starts");
  assert_eq!(loop_status(&harness)?, LoopStatus::Blocked);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert_eq!(harness.final_reports().len(), 1);
  assert!(harness.wake_count() >= 1, "the parent hears of the blocked loop");
  Ok(())
}

/// A restart while an iteration is held keeps it held, and the loop goes on. Once the floor is lowered, the held-run
/// pass starts the iteration once.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_while_an_iteration_is_held_starts_it_once_when_space_returns()
-> anyhow::Result<()> {
  let mut harness = LoopHarness::new_low_disk(vec![
    recovery_support::result_script("first words"),
    recovery_support::result_script("second words"),
  ])
  .await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;
  drop(task);
  harness.restart(LOW_FLOOR_GIB).await?;

  let child = harness.child.id.clone();
  let key = (child.clone(), run_id.clone());
  recovery_support::settle_until(|| Ok(harness.stack.adapter.held_runs().contains(&key))).await?;
  assert_eq!(builds_of_run(&harness, &run_id), 0);
  assert_eq!(loop_status(&harness)?, LoopStatus::Running);

  harness.stack.set_min_free_disk_gib(0)?;
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.stack.wait_terminal(&child, &run_id).await?;
  harness.track_processes();
  assert_eq!(builds_of_run(&harness, &run_id), 1, "the held iteration starts once");
  Ok(())
}

/// Registers one iteration Run of the harness's loop as the loop registers its iterations, with no launch.
async fn register_unlaunched_iteration(
  harness: &LoopHarness,
  position: i64,
) -> anyhow::Result<String> {
  let run_id = format!("iteration-{position}");
  let owner_ref =
    sequence::loop_owner_ref(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id);
  let record = RunRecord {
    backend: Some(recovery_support::BACKEND_ID.to_string()),
    model: Some(format!("{}-model", recovery_support::BACKEND_ID)),
    sequence_ref: Some(SequenceRef {
      kind: sequence::SEQUENCE_KIND.to_string(),
      owner_ref,
      position,
    }),
    ..recovery_support::synthetic_run(&harness.child.id, &run_id, RunKind::Iteration)
  };
  harness.stack.register(record).await?;
  Ok(run_id)
}

/// An iteration registered after the second pass of a user's stop never launches. Its launch decision reads the stopped
/// loop and withholds it before the disk check, so it is not held for space either.
#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_registered_after_the_second_pass_of_a_stop_never_launches()
-> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  assert!(
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?,
    "the user's stop finds the running loop"
  );
  let run_id = register_unlaunched_iteration(&harness, 1).await?;

  let settlement = harness.stack.adapter.execute_run(&harness.child.id, &run_id).await?;
  assert!(settlement.withheld.is_some(), "the stopped loop's iteration is withheld");
  assert!(harness.stack.adapter.held_runs().is_empty(), "it is withheld, not held for disk");
  assert_eq!(builds_of_run(&harness, &run_id), 0);
  assert!(child_has_event(&harness, event_types::RUN_LAUNCH_WITHHELD));
  assert!(child_has_event(&harness, event_types::RUN_STOP_REQUESTED));
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  Ok(())
}

/// A user's stop whose second pass fails leaves an unlaunched iteration without its stop fact. The retry finds no running
/// loop, so the iteration's launch decision must withhold it: with the space back, it builds nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_second_pass_leaves_an_unlaunched_iteration_that_never_builds()
-> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  harness.stack.set_min_free_disk_gib(0)?;
  let run_id = register_unlaunched_iteration(&harness, 1).await?;

  let fault = write_faults::inject_chat_append_fault(
    harness.stack.store(),
    event_types::RUN_STOP_REQUESTED,
    &[harness.child.id.as_str()],
    1,
    libc::EIO,
  );
  let stop =
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id).await;
  drop(fault);
  assert!(
    stop.is_err(),
    "the second pass's stop of the iteration fails, and the user's stop reports it"
  );
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert!(
    !child_has_event(&harness, event_types::RUN_STOP_REQUESTED),
    "the failed stop wrote no fact"
  );

  let settlement = harness.stack.adapter.execute_run(&harness.child.id, &run_id).await?;
  assert!(settlement.withheld.is_some(), "the stopped loop's iteration is withheld at its launch");
  assert_eq!(builds_of_run(&harness, &run_id), 0, "the iteration never reaches its backend");
  Ok(())
}

/// A held iteration whose loop reads as stopped, with no durable stop of its own, does not start when the space returns.
/// Its launch decision withholds it, and the loop ends as stopped with its child closed.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_iteration_of_a_stopped_loop_ends_without_a_build_when_space_returns()
-> anyhow::Result<()> {
  let harness =
    LoopHarness::new_low_disk(vec![recovery_support::result_script("never words")]).await?;
  let task = harness.start_loop(2);
  let run_id = held_iteration(&harness).await?;

  // The loop reads as stopped while its held iteration has no stop of its own, as a stop whose second pass is lost leaves it.
  let running =
    command::find_running_loop(&harness.stack.cfg, &harness.manager.id)?.expect("the loop runs");
  command::mark_loop_stopped(&harness.stack.cfg, &harness.manager.id, running)?;
  harness.stack.set_min_free_disk_gib(0)?;
  harness.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
  harness.finish_loop(task).await;

  assert_eq!(
    builds_of_run(&harness, &run_id),
    0,
    "the stopped iteration never reaches its backend"
  );
  assert!(child_has_event(&harness, event_types::RUN_LAUNCH_WITHHELD));
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), 1, "no second iteration starts");
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// The file each process of a restart test adds a line to when it starts.
const STARTS: &str = "starts";

/// A script that records its start under `dir`, waits for `gate` when one is named, and ends with a result.
fn counted_script(dir: &Path, gate: Option<&Path>) -> String {
  let wait = gate.map_or(String::new(), |gate| {
    format!("until [ -e '{}' ]; do sleep 0.05; done; ", gate.display())
  });
  format!(
    "echo start >> '{}'; {wait}{}",
    dir.join(STARTS).display(),
    recovery_support::result_script("done")
  )
}

/// The events of one type in the manager's history.
fn manager_events(harness: &LoopHarness, event_type: &str) -> usize {
  harness
    .events(&harness.manager.id)
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_type))
    .count()
}

fn final_report_events(harness: &LoopHarness) -> usize {
  [sequence::IMPROVE_COMPLETED, sequence::IMPROVE_FAILED, sequence::IMPROVE_STOPPED]
    .iter()
    .map(|event_type| manager_events(harness, event_type))
    .sum()
}

async fn closed(harness: &LoopHarness) -> anyhow::Result<()> {
  recovery_support::settle_until(|| {
    harness.track_processes();
    Ok(child_close_facts(&harness.events(&harness.child.id)).len() == 1)
  })
  .await
}

/// What a loop of `iterations` iterations leaves, however often its server restarted.
async fn assert_complete(
  harness: &LoopHarness,
  dir: &Path,
  iterations: usize,
) -> anyhow::Result<()> {
  closed(harness).await?;
  let runs = harness.stack.run_records(&harness.child.id)?;
  assert_eq!(runs.len(), iterations, "one run per iteration");
  for run in &runs {
    assert!(run.pid.is_some(), "each iteration ran");
  }
  let starts = std::fs::read_to_string(dir.join(STARTS)).unwrap_or_default();
  assert_eq!(starts.lines().count(), iterations, "no iteration runs twice");
  assert_eq!(harness.iteration_reports().len(), iterations);
  assert_eq!(manager_events(harness, sequence::IMPROVE_ITERATION_COMPLETED), iterations);
  assert_eq!(final_report_events(harness), 1);
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  assert_ne!(loop_status(harness)?, LoopStatus::Running);
  assert!(!command::active_lock_path(&harness.stack.cfg, &harness.manager.id).exists());
  Ok(())
}

/// A loop whose iterations wait for their gate files.
async fn gated_loop(iterations: usize) -> anyhow::Result<(LoopHarness, Vec<PathBuf>, TempDir)> {
  let gates_dir = tempfile::tempdir()?;
  let gates: Vec<PathBuf> =
    (1..=iterations).map(|n| gates_dir.path().join(format!("gate{n}"))).collect();
  let scripts = gates.iter().map(|gate| counted_script(gates_dir.path(), Some(gate))).collect();
  let harness = LoopHarness::new(&[], &[], scripts).await?;
  Ok((harness, gates, gates_dir))
}

async fn running_run(harness: &LoopHarness, count: usize) -> anyhow::Result<()> {
  recovery_support::settle_until(|| {
    harness.track_processes();
    let runs = harness.stack.run_records(&harness.child.id)?;
    Ok(runs.len() == count && runs.iter().all(|run| run.pid.is_some()))
  })
  .await
}

async fn restart_at(point: &'static str, iteration: i64) -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let scripts = vec![counted_script(dir.path(), None), counted_script(dir.path(), None)];
  let mut harness = LoopHarness::new(&[], &[], scripts).await?;
  let reached = charliebot_improve::crash_point::arm(point, iteration);
  let task = harness.start_loop(2);
  tokio::time::timeout(Duration::from_secs(30), reached).await??;
  harness.track_processes();
  drop(task);
  harness.restart(0).await?;
  assert_complete(&harness, dir.path(), 2).await
}

macro_rules! restart_point_tests {
  ($($name:ident: $point:literal at $iteration:literal,)*) => {$(
    #[tokio::test]
    #[ignore = "integration"]
    async fn $name() -> anyhow::Result<()> {
      restart_at($point, $iteration).await
    }
  )*};
}

restart_point_tests! {
  a_restart_before_the_run_is_admitted_completes_the_loop: "before_admit" at 2,
  a_restart_after_the_run_is_admitted_completes_the_loop: "admitted" at 2,
  a_restart_after_the_run_ends_completes_the_loop: "run_ended" at 1,
  a_restart_after_the_judgment_completes_the_loop: "judged" at 1,
  a_restart_between_a_report_and_the_next_iteration_completes_the_loop: "reported" at 1,
  a_restart_before_the_merge_back_completes_the_loop: "before_landing" at 2,
  a_restart_after_the_merge_back_completes_the_loop: "landed" at 2,
  a_restart_after_the_final_report_completes_the_loop: "final_reported" at 2,
  a_restart_after_the_end_status_completes_the_loop: "status_saved" at 2,
  a_restart_before_the_close_completes_the_loop: "unlocked" at 2,
}

/// Runs one server's lifetime on a runtime of its own. Its end takes every task of that server with it, as a process
/// exit does, and leaves the agent processes running.
fn server_lifetime<T>(life: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let result = runtime.block_on(life);
  runtime.shutdown_background();
  result
}

#[test]
#[ignore = "integration"]
fn repeated_restarts_leave_one_controller_and_a_complete_loop() -> anyhow::Result<()> {
  let (mut harness, gates, dir) = server_lifetime(async {
    let (harness, gates, dir) = gated_loop(3).await?;
    let task = harness.start_loop(3);
    running_run(&harness, 1).await?;
    drop(task);
    Ok((harness, gates, dir))
  })?;
  // Two restarts a moment apart, then one restart in each iteration.
  server_lifetime(harness.restart(0))?;
  server_lifetime(harness.restart(0))?;
  for (index, gate) in gates.iter().enumerate().take(2) {
    server_lifetime(async {
      harness.restart(0).await?;
      std::fs::write(gate, "")?;
      running_run(&harness, index + 2).await
    })?;
  }
  server_lifetime(async {
    harness.restart(0).await?;
    std::fs::write(&gates[2], "")?;
    assert_complete(&harness, dir.path(), 3).await
  })
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stop_recorded_while_no_server_runs_ends_the_taken_over_loop() -> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  let task = harness.start_loop(2);
  running_run(&harness, 1).await?;
  drop(task);
  let state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  command::mark_loop_stopped(&harness.stack.cfg, &harness.manager.id, state)?;
  harness.restart(0).await?;
  std::fs::write(&gates[0], "")?;
  assert_complete(&harness, dir.path(), 1).await?;
  assert_eq!(manager_events(&harness, sequence::IMPROVE_STOPPED), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stop_right_after_the_restart_ends_the_taken_over_loop() -> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  let task = harness.start_loop(2);
  running_run(&harness, 1).await?;
  drop(task);
  harness.restart(0).await?;
  assert!(
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?
  );
  std::fs::write(&gates[0], "")?;
  assert_complete(&harness, dir.path(), 1).await?;
  assert_eq!(manager_events(&harness, sequence::IMPROVE_STOPPED), 1);
  Ok(())
}

/// A taken-over loop reads no origin: its worktree and base were settled before the restart, so a remote that is gone
/// does not stop it.
#[tokio::test]
#[ignore = "integration"]
async fn a_taken_over_loop_completes_with_origin_unreachable() -> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  let task = harness.start_loop(2);
  running_run(&harness, 1).await?;
  drop(task);
  let status = Command::new("git")
    .args(["remote", "set-url", "origin", "/nonexistent/origin.git"])
    .current_dir(&harness._repo.repo)
    .status()?;
  anyhow::ensure!(status.success(), "git remote set-url failed");
  harness.restart(0).await?;
  std::fs::write(&gates[0], "")?;
  std::fs::write(&gates[1], "")?;
  assert_complete(&harness, dir.path(), 2).await
}

/// A taken-over loop reads no origin: a local base commit that origin lacks is one a fresh start's base resolution
/// would refuse, and the takeover goes on regardless.
#[tokio::test]
#[ignore = "integration"]
async fn a_taken_over_loop_completes_with_a_local_base_commit_that_is_not_pushed()
-> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  let task = harness.start_loop(2);
  running_run(&harness, 1).await?;
  drop(task);
  let status = Command::new("git")
    .args(["commit", "-q", "--allow-empty", "-m", "local base work"])
    .current_dir(&harness._repo.repo)
    .status()?;
  anyhow::ensure!(status.success(), "git commit failed");
  harness.restart(0).await?;
  std::fs::write(&gates[0], "")?;
  std::fs::write(&gates[1], "")?;
  assert_complete(&harness, dir.path(), 2).await
}

/// A stop written while a new loop's controller is inside the worktree step survives the step's state save: the save
/// keeps the status it finds, and the loop ends stopped before any iteration launches.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_during_the_worktree_state_save_ends_a_new_loop() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![recovery_support::result_script("done"), recovery_support::result_script("done")],
  )
  .await?;
  let (reached, release) = charliebot_improve::crash_point::hold("state_save", 0);
  let task = harness.start_loop(2);
  tokio::time::timeout(Duration::from_secs(30), reached).await??;
  assert!(
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?
  );
  release.send(()).expect("the held controller is waiting");
  harness.finish_loop(task).await;

  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(manager_events(&harness, sequence::IMPROVE_STOPPED), 1);
  assert!(harness.stack.run_records(&harness.child.id)?.is_empty());
  assert!(harness.scripts.builds().is_empty());
  closed(&harness).await?;
  Ok(())
}

/// The same stop for a taken-over loop: the running iteration is still followed and judged, and the loop ends stopped
/// before the next one launches.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_during_the_worktree_state_save_ends_a_taken_over_loop() -> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  let task = harness.start_loop(2);
  running_run(&harness, 1).await?;
  drop(task);
  let (reached, release) = charliebot_improve::crash_point::hold("state_save", 0);
  harness.restart(0).await?;
  tokio::time::timeout(Duration::from_secs(30), reached).await??;
  assert!(
    user_stop::stop_user_loop(harness.stack.store(), &harness.stack.cfg, &harness.manager.id)
      .await?
  );
  release.send(()).expect("the held controller is waiting");
  std::fs::write(&gates[0], "")?;
  std::fs::write(&gates[1], "")?;
  assert_complete(&harness, dir.path(), 1).await?;
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(manager_events(&harness, sequence::IMPROVE_STOPPED), 1);
  Ok(())
}

/// The fields a server from before the takeover reads. It ignores any other.
#[derive(serde::Deserialize)]
struct EarlierState {
  status: LoopStatus,
  server_pid: Option<i64>,
}

#[tokio::test]
#[ignore = "integration"]
async fn a_state_without_the_iteration_count_is_taken_over_and_an_earlier_server_reads_the_new_one()
-> anyhow::Result<()> {
  let (mut harness, gates, dir) = gated_loop(2).await?;
  std::fs::write(&gates[0], "")?;
  let task = harness.start_loop(2);
  running_run(&harness, 2).await?;
  drop(task);
  let path = command::loop_dir(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)
    .join(command::STATE_FILE);
  let text = std::fs::read_to_string(&path)?;
  let earlier: EarlierState = serde_json::from_str(&text)?;
  assert_eq!(earlier.status, LoopStatus::Running);
  assert!(earlier.server_pid.is_some());
  let mut state: Value = serde_json::from_str(&text)?;
  state.as_object_mut().expect("the state is an object").remove("iterations");
  std::fs::write(&path, state.to_string())?;
  harness.restart(0).await?;
  std::fs::write(&gates[1], "")?;
  assert_complete(&harness, dir.path(), 2).await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_loop_that_cannot_be_taken_over_is_interrupted_and_reported() -> anyhow::Result<()> {
  let (mut harness, gates, _dir) = gated_loop(1).await?;
  let task = harness.start_loop(1);
  running_run(&harness, 1).await?;
  drop(task);
  let dir = command::loop_dir(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id);
  std::fs::remove_file(dir.join(command::GOAL_FILE))?;
  harness.restart(0).await?;
  assert_eq!(loop_status(&harness)?, LoopStatus::Interrupted);
  assert_eq!(manager_events(&harness, sequence::IMPROVE_FAILED), 1);
  assert!(!command::active_lock_path(&harness.stack.cfg, &harness.manager.id).exists());
  std::fs::write(&gates[0], "")?;
  closed(&harness).await
}

/// The push happened and the server stopped before the report: the base has moved on by the time the next server lands
/// again, and the loop still reads as landed.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_after_a_merge_back_reports_it_landed_when_the_base_moved_on()
-> anyhow::Result<()> {
  let mut harness = merge_back_loop("main").await?;
  let reached = charliebot_improve::crash_point::arm("landed", 1);
  let task = harness.start_loop(1);
  tokio::time::timeout(Duration::from_secs(30), reached).await??;
  drop(task);
  let repo = PathBuf::from(&harness.state.repo_path);
  for args in [
    &["fetch", "-q", "origin"][..],
    &["reset", "-q", "--hard", "origin/main"],
    &["commit", "-q", "--allow-empty", "-m", "another landing"],
    &["push", "-q", "origin", "HEAD:main"],
  ] {
    let status = Command::new("git").args(args).current_dir(&repo).status()?;
    anyhow::ensure!(status.success(), "git {args:?} failed");
  }
  harness.restart(0).await?;
  closed(&harness).await?;
  assert_eq!(loop_status(&harness)?, LoopStatus::Completed);
  assert_eq!(manager_events(&harness, sequence::IMPROVE_COMPLETED), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn merge_back_closes_the_worker_once() -> anyhow::Result<()> {
  let harness = merge_back_loop("main").await?;
  let origin = &harness._repo.origin;
  let before = charliebot_tasks::git::git_rev_parse(origin, "main").await.unwrap();
  harness.finish_loop(harness.start_loop(1)).await;
  let after = charliebot_tasks::git::git_rev_parse(origin, "main").await.unwrap();
  assert_ne!(before, after);
  let closes = child_close_facts(&harness.events(&harness.child.id));
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "completed");
  assert_eq!(final_report_events(&harness), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

async fn merge_back_loop(base: &str) -> anyhow::Result<LoopHarness> {
  let commit = format!(
    "command -p git commit -q --allow-empty -m work && {}",
    recovery_support::result_script("done")
  );
  let harness = LoopHarness::new(&[], &[], vec![commit]).await?;
  let mut state =
    command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
  state.base_branch = Some(base.into());
  state.merge_back = true;
  command::save_loop_state(&harness.stack.cfg, &harness.manager.id, &state)?;
  Ok(harness)
}

#[tokio::test]
#[ignore = "integration"]
async fn a_restart_before_state_save_lands_only_on_the_plain_base() -> anyhow::Result<()> {
  let mut harness = merge_back_loop("origin/main").await?;
  let (reached, _release) = charliebot_improve::crash_point::hold("state_save", 0);
  let task = harness.start_loop(1);
  tokio::time::timeout(Duration::from_secs(30), reached).await??;
  drop(task);
  harness.restart(0).await?;
  closed(&harness).await?;
  let heads = Command::new("git")
    .args(["ls-remote", "--heads", "origin"])
    .current_dir(&harness._repo.repo)
    .output()?;
  assert!(heads.status.success());
  let tip = charliebot_tasks::git::git_rev_parse(&harness._repo.repo, &harness.state.work_branch)
    .await
    .expect("the work branch exists");
  assert_eq!(String::from_utf8(heads.stdout)?, format!("{tip}\trefs/heads/main\n"));
  assert_eq!(final_report_events(&harness), 1);
  assert_eq!(harness.final_reports().len(), 1);
  Ok(())
}

/// A run that does `before` in its worktree and then writes the loop's report `iter_000<report>.md`, with `target` under
/// `### Target`.
fn reporting(report: &str, before: &str, target: &str) -> String {
  let sections = format!("### Commits\\n- none - measured\\n### Target\\n- {target}\\n");
  format!(
    "{before} cd \"$CHARLIEBOT_HOME\"/sessions/*/loops/1; \
     printf '## Iter {report}\\n{sections}' > iter_000{report}.md; {}",
    recovery_support::result_script("done")
  )
}

/// The part of a script that holds its run until the file `gate` is in the CharlieBot home.
const HELD: &str = "until [ -e \"$CHARLIEBOT_HOME/gate\" ]; do sleep 0.05; done;";

/// A run that names its conversation, registers the trigger `job` and ends its turn without a report.
fn waiting_run() -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-round"});
  // The inner quotes end the script's quoted text, so that the shell fills the value in.
  let trigger = json!({
    "id": "job",
    "session_id": "'$CHARLIEBOT_SESSION_ID'",
    "fire_at": "2999-01-01T00:00:00Z",
    "message": "job",
    "created_at": "'$(date -u +%FT%T.%6NZ)'",
  });
  format!(
    "echo '{init}'; sleep 0.5; cd \"$CHARLIEBOT_HOME/sessions/$CHARLIEBOT_SESSION_ID\"; \
     mkdir -p triggers; echo '{trigger}' > triggers/job.json; {}",
    recovery_support::result_script("done")
  )
}

/// Waits until `count` runs of the loop have ended.
async fn ended_runs(harness: &LoopHarness, count: usize) -> anyhow::Result<()> {
  recovery_support::settle_until(|| {
    harness.track_processes();
    let runs = harness.stack.run_records(&harness.child.id)?;
    Ok(runs.iter().filter(|run| run.ended_at.is_some()).count() == count)
  })
  .await
}

/// Fires the trigger `job` as the trigger owner does: the input is admitted before the trigger reads as fired. Two
/// triggers that hold no round lie beside it: one from before the round and a cancelled one.
async fn fire_job(harness: &LoopHarness) -> anyhow::Result<()> {
  let Stack { dispatch, adapter, .. } = &harness.stack;
  let child = &harness.child.id;
  let input = json!({"input_id": "job"});
  dispatch
    .admit_input(child, event_types::SCHEDULED_TRIGGER, "the job ended", ACTOR_SYSTEM, input)
    .await?;
  let pending = dispatch.pending_inputs(child)?;
  let launched = DispatchExecutor::launch(adapter.as_ref(), child, &pending, None).await?;
  assert_eq!(launched, None, "the dispatch leaves the loop child's trigger to the loop");
  let directory = harness.stack.store().session_dir(child);
  let job = trigger_files::read_trigger(&trigger_files::trigger_path(&directory, "job"))?;
  let long_ago = UtcDateTime::parse("2000-01-01T00:00:00Z").expect("the fixed time parses");
  for (id, created_at, status) in [
    ("old", long_ago, TriggerStatus::Pending),
    ("cancelled", job.created_at, TriggerStatus::Cancelled),
    ("job", job.created_at, TriggerStatus::Fired),
  ] {
    let trigger = PendingTrigger { id: id.to_string(), created_at, status, ..job.clone() };
    trigger_files::write_trigger(&directory, &trigger)?;
  }
  Ok(())
}

/// Follows a loop whose run number `waiting` waits for `job` and whose next run is held, from the start to the close.
/// With `restart`, the server restarts during the wait and again during the held run.
async fn through_a_wait(
  harness: &mut LoopHarness,
  task: ControllerTask,
  waiting: usize,
  restart: bool,
) -> anyhow::Result<()> {
  ended_runs(harness, waiting).await?;
  if restart {
    drop(task);
    harness.restart(0).await?;
  }
  tokio::time::sleep(Duration::from_secs(1)).await;
  assert_eq!(harness.stack.run_records(&harness.child.id)?.len(), waiting, "the loop waits");
  fire_job(harness).await?;
  running_run(harness, waiting + 1).await?;
  if restart {
    harness.restart(0).await?;
  }
  std::fs::write(harness.stack.cfg.charliebot_home.join("gate"), "")?;
  closed(harness).await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_confirmed_target_ends_the_loop_after_one_check() -> anyhow::Result<()> {
  for (merge_back, restart) in [(false, false), (true, false), (false, true)] {
    let commit = "command -p git commit -q --allow-empty -m work;";
    let scripts =
      vec![reporting("1", commit, "met"), waiting_run(), reporting("1_check", HELD, "met")];
    let mut harness = LoopHarness::new(&[], &[], scripts).await?;
    let mut state =
      command::require_loop_state(&harness.stack.cfg, &harness.manager.id, harness.state.loop_id)?;
    state.merge_back = merge_back;
    command::save_loop_state(&harness.stack.cfg, &harness.manager.id, &state)?;
    let task = harness.start_loop(3);
    through_a_wait(&mut harness, task, 2, restart).await?;

    assert_eq!(harness.scripts.builds().len(), 3, "one round, and one check that waited");
    assert_eq!(harness.iteration_reports().len(), 1);
    assert_eq!(loop_status(&harness)?, LoopStatus::Completed);
    let events = harness.events(&harness.manager.id);
    let report = events
      .iter()
      .find(|event| event["type"].as_str() == Some(sequence::IMPROVE_COMPLETED))
      .expect("the completed report")
      .to_value();
    assert!(report["target_check_report"].as_str().is_some_and(|path| path.ends_with("_check.md")));
    assert_eq!(report["merge_result"]["merged"].as_bool(), merge_back.then_some(true));
    let close = child_close_facts(&harness.events(&harness.child.id)).remove(0);
    assert!(close.to_string().contains("iter_0001_check.md"), "{close}");
    assert_eq!(close[event_types::RUN_IDS].as_array().map(Vec::len), Some(1), "the round's run");
  }
  Ok(())
}

/// Round 2 starts, and reads in the check report, when there is a readable one, that the target is not met. The check's
/// commit stays off the branch, and its checkout is gone.
#[tokio::test]
#[ignore = "integration"]
async fn an_unconfirmed_target_runs_the_next_round() -> anyhow::Result<()> {
  let check = |before: &str, target: &str| reporting("1_check", before, target);
  let commit = "command -p git commit -q --allow-empty -m work;";
  for (case, check, reads_report) in [
    ("refused", check("", "not met"), true),
    ("without a report", recovery_support::result_script("done"), false),
    ("not UTF-8", check("", r"met\n\377"), false),
    ("with a commit", check(commit, "met"), true),
    ("with a failed run", format!("({}) > /dev/null; exit 1", check("", "met")), true),
  ] {
    let scripts = vec![reporting("1", "", "met"), check, reporting("2", "", "not met")];
    let harness = LoopHarness::new(&[], &[], scripts).await?;
    harness.finish_loop(harness.start_loop(2)).await;
    closed(&harness).await?;

    let builds = harness.scripts.builds();
    assert_eq!(builds.len(), 3, "{case}: round, check, round");
    assert_eq!(builds[2].prompt_contains("- not met"), reads_report, "{case}");
    assert_eq!(harness.iteration_reports().len(), 2, "{case}");
    assert_ne!(loop_status(&harness)?, LoopStatus::Completed, "{case}");
    let repo = &harness._repo.repo;
    let tip = git_rev_parse(repo, &harness.state.work_branch).await;
    assert_eq!(tip, git_rev_parse(repo, "main").await, "{case}: the rounds committed nothing");
    let checkouts = std::fs::read_dir(&harness.stack.cfg.paths.worktree_dir)?;
    assert_eq!(checkouts.count(), 1, "{case}: only the loop's own");
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_waiting_round_continues_once_when_its_trigger_fires() -> anyhow::Result<()> {
  for restart in [false, true] {
    let scripts = vec![waiting_run(), reporting("1", HELD, "not met")];
    let mut harness = LoopHarness::new(&[], &[], scripts).await?;
    let task = harness.start_loop(1);
    through_a_wait(&mut harness, task, 1, restart).await?;

    let wake = &harness.scripts.builds()[1];
    assert_eq!(wake.launch.extra_flags, ["--resume", "native-round"]);
    assert!(wake.prompt_contains("the job ended"));
    let runs = harness.stack.run_records(&harness.child.id)?;
    assert_eq!(runs.len(), 2, "one fire starts one run");
    assert_eq!(runs[0].worktree_path, runs[1].worktree_path);
    assert_eq!(runs[0].sequence_ref, runs[1].sequence_ref, "one round");
    assert_eq!(harness.iteration_reports().len(), 1);
    assert_eq!(final_report_events(&harness), 1);
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stop_during_a_wait_ends_the_loop() -> anyhow::Result<()> {
  let harness = LoopHarness::new(&[], &[], vec![waiting_run()]).await?;
  let task = harness.start_loop(3);
  ended_runs(&harness, 1).await?;
  let Stack { cfg, .. } = &harness.stack;
  assert!(user_stop::stop_user_loop(harness.stack.store(), cfg, &harness.manager.id).await?);
  harness.finish_loop(task).await;
  closed(&harness).await?;
  assert_eq!(loop_status(&harness)?, LoopStatus::Stopped);
  assert_eq!(harness.scripts.builds().len(), 1);
  Ok(())
}

/// An iteration that declares a stop reports `blocked` with the worker's words, and the loop still runs to its end.
#[tokio::test]
#[ignore = "integration"]
async fn an_iteration_that_declares_a_stop_reports_blocked() -> anyhow::Result<()> {
  let harness = LoopHarness::new(
    &[],
    &[],
    vec![
      recovery_support::result_script("BLOCKED: approve the login"),
      recovery_support::result_script("second words"),
    ],
  )
  .await?;

  harness.finish_loop(harness.start_loop(2)).await;

  let reports = harness.iteration_reports();
  assert_eq!(reports.len(), 2);
  assert_eq!(reports[0]["outcome"], "blocked");
  assert!(reports[0]["summary"].as_str().is_some_and(|text| text.contains("approve the login")));
  assert_eq!(reports[1]["outcome"], "success");
  assert_eq!(child_close_facts(&harness.events(&harness.child.id)).len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_declared_stop_with_a_pending_trigger_ends_the_round_or_check() -> anyhow::Result<()> {
  for (check, restart) in [(false, false), (true, false), (true, true)] {
    let mut scripts = Vec::new();
    if check {
      scripts.push(reporting("1", "", "met"));
    }
    scripts.push(waiting_run().replace("done", "BLOCKED: approve the login"));
    let mut harness = LoopHarness::new(&[], &[], scripts).await?;
    if restart {
      let reached = charliebot_improve::crash_point::arm("final_reported", 1);
      let task = harness.start_loop(1);
      tokio::time::timeout(Duration::from_secs(30), reached).await??;
      harness.track_processes();
      drop(task);
      harness.restart(0).await?;
    } else {
      harness.finish_loop(harness.start_loop(1)).await;
    }
    closed(&harness).await?;
    assert_eq!(final_report_events(&harness), 1);
    assert_eq!(harness.scripts.builds().len(), if check { 2 } else { 1 });
    if check {
      assert_eq!(loop_status(&harness)?, LoopStatus::Blocked, "restart={restart}");
      let close = child_close_facts(&harness.events(&harness.child.id)).remove(0);
      assert!(close.to_string().contains("approve the login"), "{close}");
    } else {
      let reports = harness.iteration_reports();
      assert_eq!(reports.len(), 1);
      assert_eq!(reports[0]["outcome"], "blocked");
      assert!(reports[0]["summary"].as_str().unwrap().contains("approve the login"));
    }
  }
  Ok(())
}
