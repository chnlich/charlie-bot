//! Startup recovery: the node pass and the boot pass over crash windows.
//!
//! Tests without a store-level write-fault seam exercise the boot retry at the completion boundary.

// The test futures in this file exceed rustc's default query depth once the landing code of main is merged with the
// landing code of this branch; rustc then stops with "queries overflow the depth limit".
#![recursion_limit = "256"]

#[allow(dead_code)]
mod process_guard;
mod recovery_support;
#[path = "recovery/stop_begun.rs"]
mod stop_begun;

use axum::Router;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::spawn::SpawnSpec;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::ReviewImageReads;
use charliebot_store::Store;
use charliebot_tasks::test_support::recovery_support::{
  events_script, result_script, script_run_spec,
};
use std::any::Any;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;
use time::OffsetDateTime;
use tokio::runtime::Builder;
use tokio::runtime::Runtime;

use anyhow::Context;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use charliebot_agents::model_pool;
use charliebot_agents::transport::identity;
use charliebot_core::config::{
  BackendOption, CallClass, CallTarget, CharlieBotConfig, PoolBilling, PoolConfig, PoolMember,
};
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, Env,
  LaunchArgs, ResumeStyle, Translate, TransportKind,
};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::ReattachHold;
use charliebot_services::sequence::{SequenceCompletion, SequenceExecutor};
use charliebot_store::ChatEvent;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, TaskType, UtcDateTime};
use charliebot_store::run_records::{
  self, CURSOR_NAME, RAW_LOG_NAME, RUN_EVENTS_NAME, RetryRunFields, RunKind, RunOutcome,
  RunOutcomeKind, RunRecord, SequenceRef,
};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::write_faults::{self, Hit};
use charliebot_store::{CreateTask, PatchTask, TaskCaller, control_events};
use charliebot_tasks::UNWATCHED_END;
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::execution::{
  RunEndGate, RunEndPoint, TaskExecutionAdapter, is_out_of_space_error,
};
use charliebot_tasks::master_state::{
  MasterTurnRequest, TaskFinishCallback, TaskRunBinding, TaskSpawnCallback,
};
use charliebot_tasks::recovery::{self, PassCounters};
use process_guard::ProcessGroupGuard;
use recovery_support::{
  BACKEND_ID, BACKEND_TYPE, DECLARED_POOL_ID, LOOP_KIND, LogCapture, LoopClose, LoopMarker,
  PROBE_KIND, Scripts, Stack, SyntheticRepo, cold_read_spec, implement_spec, last_child_report,
  script_option, scripted_type, stage_raw_error, synthetic_run, task_spec_markdown,
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// The stop request a node that closed before its queued run settles it with (`closed_task_stop_request_id`).
fn closed_task_stop(run_id: &str) -> String {
  format!("closed-task:{run_id}")
}

#[test]
#[ignore = "subprocess entry point for durable capture recovery"]
fn final_stdout_supervisor_subprocess_entry() {
  let Some(capture_dir) = std::env::var_os("TEST_CAPTURE_DIR") else { return };
  charliebot_agents::transport::final_stdout::supervise(&[capture_dir]).unwrap();
}

async fn captured_run(
  stack: &Stack,
  node: &SessionMetadata,
  kind: RunKind,
  guard: &ProcessGroupGuard,
) -> anyhow::Result<Child> {
  use charliebot_agents::transport::final_stdout;
  let run_id = "captured";
  stack
    .register(RunRecord {
      backend: Some("capture".into()),
      model: Some("capture-model".into()),
      ..synthetic_run(&node.id, run_id, kind)
    })
    .await?;
  let directory = stack.store().run_dir(&node.id, run_id);
  let response = json!([
    {"type": "session_attached", "session_id": "captured-native-id"},
    {"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "captured answer"}]}},
    {"type": "result", "subtype": "success", "result": "captured answer", "usage": {
      "input_tokens": 10, "output_tokens": 23, "cache_read_input_tokens": 3
    }}
  ]);
  let spec = SpawnSpec::new(
    "/bin/sh",
    vec![
      "-c".into(),
      format!(
        "printf '%s' $$ > started; while [ ! -e release ]; do sleep 0.01; done; printf '%s' '{}'",
        response,
      )
      .into(),
    ],
    Some(directory.clone()),
    HashMap::new(),
    None,
    SessionCgroupConfig::disabled(),
  );
  final_stdout::prepare(&spec, &directory, &LaunchArgs::default(), None)?;
  let child = Command::new(std::env::current_exe()?)
    .args(["--exact", "final_stdout_supervisor_subprocess_entry", "--ignored"])
    .env("TEST_CAPTURE_DIR", &directory)
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .current_dir(&directory)
    .process_group(0)
    .stdout(Stdio::null())
    .stderr(Stdio::inherit())
    .spawn()?;
  guard.track(child.id());
  let pin = identity::pin_process_identity(child.id());
  stack
    .launch(
      &node.id,
      run_id,
      pin.pid,
      pin.pid_start.as_deref().context("capture supervisor has an identity")?,
    )
    .await?;
  // The shell creates `started` before it writes its pid, so the file exists before its contents do.
  settle_until(|| {
    Ok(
      std::fs::read_to_string(directory.join("started"))
        .is_ok_and(|pid| pid.parse::<u32>().is_ok()),
    )
  })
  .await
  .context("capture command starts")?;
  Ok(child)
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_recovery_delivers_live_and_dead_runs_and_parent_reports() -> anyhow::Result<()>
{
  for dead in [false, true] {
    for profile in [TaskProfile::Worker, TaskProfile::Manager] {
      let log = LogCapture::default();
      let _capture = log.install();
      let guard = ProcessGroupGuard::new();
      let mut option = script_option("capture", "exit 0");
      option.type_fields.insert("final_stdout".into(), true.into());
      let stack = Stack::start_with_package(
        vec![script_option(BACKEND_ID, &recovery_support::result_script("report noted")), option],
        vec![BACKEND_ID.to_string()],
        SUBMIT_READER,
      )
      .await?;
      stack.write_access_key()?;
      let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
      let node = stack
        .node(
          "captured",
          Some(&parent.id),
          profile,
          (profile == TaskProfile::Worker).then(script_run_spec),
        )
        .await?;
      let kind = if profile == TaskProfile::Worker { RunKind::Work } else { RunKind::ManagerTurn };
      let mut child = captured_run(&stack, &node, kind, &guard).await?;
      let directory = stack.store().run_dir(&node.id, "captured");
      let mut completed = None;
      if dead {
        std::fs::write(directory.join("release"), "")?;
        settle_until(|| Ok(child.try_wait()?.is_some())).await?;
        completed = charliebot_agents::transport::recovery::raw_completion_time(
          &directory.join(RAW_LOG_NAME),
        );
      }
      let counters = stack.node_pass(&node.id).await?;
      assert_eq!((counters.resumed, counters.drained), if dead { (0, 1) } else { (1, 0) });
      if !dead {
        assert!(child.try_wait()?.is_none());
        assert!(run_records::terminal_outcome(&stack.run_events(&node.id)?, "captured")?.is_none());
        std::fs::write(directory.join("release"), "")?;
      }
      assert_eq!(
        stack
          .wait_terminal(&node.id, "captured")
          .await
          .with_context(|| format!("profile={profile:?} dead={dead}: {}", log.text()))?,
        RunOutcomeKind::Success
      );
      child.wait()?;
      let run = stack.store().read_run_sync(&node.id, "captured")?.unwrap();
      assert_eq!(run.exit_code, Some(0));
      assert_eq!(run.output_keys, ["captured-answer"]);
      if let Some(completed) = completed {
        assert_eq!(
          run.ended_at.unwrap().into_inner().unix_timestamp_nanos() / 1_000,
          completed.unix_timestamp_nanos() / 1_000
        );
      }
      let events: Vec<Value> = if profile == TaskProfile::Worker {
        std::fs::read_to_string(directory.join(run_records::RUN_EVENTS_NAME))?
          .lines()
          .map(serde_json::from_str)
          .collect::<Result<_, _>>()?
      } else {
        stack.run_event_values(&node.id)?
      };
      assert!(
        events.iter().any(|event| event.to_string().contains("captured answer")),
        "{profile:?}: {events:?}"
      );
      assert!(events.iter().any(|event| event["usage"]["output_tokens"] == 23));
      if profile == TaskProfile::Worker {
        settle_until(|| Ok(!stack.child_reports(&parent.id)?.is_empty())).await?;
        let report = stack.child_reports(&parent.id)?;
        assert_eq!(report[0]["outcome"], "completed");
        assert_eq!(report[0]["result_refs"], json!(["run:captured"]));
      }
    }
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_stop_of_an_adopted_run_ends_its_process() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let mut option = script_option("capture", "exit 0");
  option.type_fields.insert("final_stdout".into(), true.into());
  let stack = Stack::start_with(
    vec![script_option(BACKEND_ID, "exit 0"), option],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let node = stack.node("captured", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  let mut child = captured_run(&stack, &node, RunKind::Work, &guard).await?;
  let agent_pid =
    std::fs::read_to_string(stack.store().run_dir(&node.id, "captured").join("started"))?
      .parse()?;
  assert_eq!(stack.node_pass(&node.id).await?.resumed, 1);
  settle_until(|| {
    Ok(stack.adapter.resume_follows().contains(&(node.id.clone(), "captured".into())))
  })
  .await?;
  stack.store().request_stop(&node.id, "captured", "operator-stop").await?;
  settle_until(|| Ok(child.try_wait()?.is_some())).await?;
  settle_until(|| Ok(identity::read_pid_stat(agent_pid).is_none_or(|stat| stat.has_ended())))
    .await?;
  assert_eq!(stack.wait_terminal(&node.id, "captured").await?, RunOutcomeKind::Interrupted);
  Ok(())
}

/// A reader of synthetic submit lines: each `submitted:<key>` names a key, and the captured answer names one too.
fn submitted_keys(line: &[u8]) -> Vec<String> {
  let line = String::from_utf8_lossy(line);
  let mut keys: Vec<String> = line
    .split("submitted:")
    .skip(1)
    .filter_map(|rest| rest.split(['"', '\\']).next())
    .map(str::to_string)
    .collect();
  if line.contains("captured answer") {
    keys.push("captured-answer".to_string());
  }
  keys
}

const SUBMIT_READER: recovery_support::PackageRegistration =
  ("tests.submit_reader", |registry| registry.output_keys(submitted_keys));

fn submit_line(key: &str) -> String {
  json!({"type": "assistant", "message": {"role": "assistant",
    "content": [{"type": "text", "text": format!("submitted:{key}")}]}})
  .to_string()
}

fn output_keys(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<Vec<String>> {
  Ok(stack.store().read_run_sync(session_id, run_id)?.context("the run is recorded")?.output_keys)
}

/// A manager turn and a worker run record the keys their output names: as the server launches and follows them, as a
/// restarted server follows a live process, as it drains a process that ended unseen, and before it ends a run on a
/// recorded stop.
#[tokio::test]
#[ignore = "integration"]
async fn output_keys_are_recorded_in_manager_turns_and_worker_runs() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _capture = log.install();
  let guard = ProcessGroupGuard::new();
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "done"});
  let script = format!("printf '%s\\n' '{}' '{result}'", submit_line("launched-1"));
  let stack = Stack::start_with_package(
    vec![script_option(BACKEND_ID, &script)],
    vec![BACKEND_ID.to_string()],
    SUBMIT_READER,
  )
  .await?;
  stack.write_access_key()?;
  for (name, profile, kind) in [
    ("worker", TaskProfile::Worker, RunKind::Work),
    ("manager", TaskProfile::Manager, RunKind::ManagerTurn),
  ] {
    let spec = (profile == TaskProfile::Worker).then(script_run_spec);
    let launched = stack.node(&format!("{name}-launched"), None, profile, spec.clone()).await?;
    // A manager turn launches from its pending input, a worker run from its queued record.
    if profile == TaskProfile::Manager {
      stack
        .dispatch
        .admit_input(&launched.id, event_types::USER, "Start.", "user", json!({}))
        .await?;
    } else {
      stack.queue_run(&launched.id, "run-a", kind).await?;
      stack.claim(&launched.id, "run-a").await?;
    }
    stack.boot().await?;
    settle_until(|| {
      Ok(
        stack.store().list_run_records_sync(&launched.id)?.iter().any(|run| run.ended_at.is_some()),
      )
    })
    .await
    .with_context(|| format!("{name} launched: {}", log.text()))?;
    let runs = stack.store().list_run_records_sync(&launched.id)?;
    assert_eq!(runs[0].output_keys, ["launched-1"], "{name}");

    for (case, live, stopped) in
      [("live", true, false), ("ended", false, false), ("stopped", true, true)]
    {
      let node = stack.node(&format!("{name}-{case}"), None, profile, spec.clone()).await?;
      stack.queue_run(&node.id, "run-a", kind).await?;
      let run_dir = stack.store().run_dir(&node.id, "run-a");
      std::fs::create_dir_all(&run_dir)?;
      // The first line's key is on the record already, as when the server stopped before its cursor write.
      let output = format!("{}\n{}\n{result}\n", submit_line("seen-1"), submit_line("down-2"));
      std::fs::write(run_dir.join(RAW_LOG_NAME), output)?;
      stack.store().record_output_keys(&node.id, "run-a", vec!["seen-1".to_string()]).await?;
      let mut process = Command::new("/bin/sleep")
        .arg("30")
        .env(CHARLIEBOT_HOME_ENV, stack.home.path())
        .process_group(0)
        .spawn()?;
      guard.track(process.id());
      let pid_start =
        identity::pin_process_identity(process.id()).pid_start.context("a live process")?;
      stack.launch(&node.id, "run-a", process.id(), &pid_start).await?;
      if !live {
        process.kill()?;
        process.wait()?;
      }
      if stopped {
        let lock = stack.store().control_lock().await;
        stack.store().append_stop_request_locked(&lock, &node.id, "run-a", "stop-1").await?;
      }
      stack.node_pass(&node.id).await?;
      if live && !stopped {
        settle_until(|| Ok(output_keys(&stack, &node.id, "run-a")?.len() == 2))
          .await
          .with_context(|| format!("{name} {case} keys: {}", log.text()))?;
        process.kill()?;
      }
      process.wait()?;
      stack
        .wait_terminal(&node.id, "run-a")
        .await
        .with_context(|| format!("{name} {case}: {}", log.text()))?;
      assert_eq!(output_keys(&stack, &node.id, "run-a")?, ["seen-1", "down-2"], "{name} {case}");
    }
  }
  Ok(())
}

/// One JSON request to the delegated-worker route, authenticated as the synthetic operator.
async fn post_delegate(router: &Router, body: Value) -> anyhow::Result<(StatusCode, Value)> {
  let response = router
    .clone()
    .oneshot(
      Request::builder()
        .method("POST")
        .uri("/api/internal/delegate")
        .header(header::AUTHORIZATION, "Bearer synthetic-access-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body)?))?,
    )
    .await?;
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await?;
  Ok((status, serde_json::from_slice(&bytes)?))
}

/// The `run_stop_requested` facts of one run, as their request ids.
fn stop_request_ids(events: &[ChatEvent], run_id: &str) -> Vec<String> {
  events
    .iter()
    .filter(|event| {
      event["type"].as_str() == Some("run_stop_requested")
        && event["run_id"].as_str() == Some(run_id)
    })
    .map(|event| event["request_id"].as_str().unwrap_or_default().to_string())
    .collect()
}

/// Rewrite a run's end metadata with empty `ended_at` and `exit_code`: the half-written end record a crash leaves.
fn half_write_end_record(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  let path = stack.store().run_metadata_path(session_id, run_id);
  let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
  record["ended_at"] = Value::Null;
  record["exit_code"] = Value::Null;
  std::fs::write(&path, serde_json::to_string(&record)?)?;
  Ok(())
}

/// Swap a node's subtree prompt reference on disk without appending its fact. A crash between a prompt edit's two
/// durable writes leaves this state; the store has no write-fault seam, so the test writes it directly.
fn crash_after_subtree_swap(stack: &Stack, session_id: &str, body: &str) -> anyhow::Result<String> {
  let prompt_ref = stack.store().store_prompt_body(body)?;
  let path = stack.store().metadata_path(session_id);
  let mut meta: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
  meta["subtree_prompt_ref"] = Value::String(prompt_ref.clone());
  std::fs::write(&path, serde_json::to_string(&meta)?)?;
  Ok(prompt_ref)
}

/// The `prompt_changed` facts of one task, in the order they landed.
fn prompt_facts(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .store()
      .load_chat_events_sync(session_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::PROMPT_CHANGED))
      .map(|event| event.to_value())
      .collect(),
  )
}

/// Stage a raw log whose last write is `age` before now, carrying one successful result line.
fn stage_raw_result(run_dir: &Path, age: Duration) -> anyhow::Result<SystemTime> {
  std::fs::create_dir_all(run_dir)?;
  let path = run_dir.join(RAW_LOG_NAME);
  std::fs::write(&path, "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"staged\"}\n")?;
  let stamped = SystemTime::now() - age;
  OpenOptions::new().write(true).open(&path)?.set_modified(stamped)?;
  Ok(stamped)
}

/// A queued run with a durable stop request never launches and claims nothing, and a repeated pass changes nothing.
#[tokio::test]
#[ignore = "integration"]
async fn stop_request_wins_over_launch_and_recovery() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-stopped", RunKind::Work).await?;
  stack.claim(&worker.id, "run-stopped").await?;
  stack.store().request_stop(&worker.id, "run-stopped", "stop-1").await?;

  stack.boot().await?;

  let events = stack.run_events(&worker.id)?;
  assert!(run_records::stop_requested_in_events(&events, "run-stopped", None));
  let run =
    stack.store().read_run_sync(&worker.id, "run-stopped")?.expect("the queued run is recorded");
  assert_eq!(run.pid, None, "a stop request keeps the queued run from launching");
  assert!(run_records::terminal_outcome(&events, "run-stopped")?.is_none());

  let facts = events.len();
  stack.boot().await?;
  assert_eq!(stack.run_events(&worker.id)?.len(), facts, "a repeated pass records nothing new");
  Ok(())
}

/// A delegated repo-less script run creates its worker once, and a lost-response replay returns that same child and
/// Run while persisting the task card in the manager's chat.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_creates_one_worker_and_replays_the_same_run() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start(
    r#"printf '%s\n' '{"type":"result","subtype":"success","result":"Synthetic worker finished"}'"#,
  )
  .await?;
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let parent = stack.node("delegate-parent", None, TaskProfile::Manager, None).await?;

  // The user message authorizes takeoff but must not launch a manager turn in this route-focused test.
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(&parent.id, event_types::USER, "Start the synthetic task.", "user", json!({}))
    .await?;
  stack.dispatch.set_executor(Some(stack.adapter.clone()));

  let router = charliebot_tasks::routes::routes(&stack.tasks);
  let body = json!({
    "session_id": parent.id,
    "description": task_spec_markdown("Synthetic repo-less task"),
    "task_type": "script-run",
    "request_id": "synthetic-delegate-request",
    "backend": "fake",
  });
  let (first_status, first) = post_delegate(&router, body.clone()).await?;
  assert_eq!(first_status, StatusCode::OK, "{first}");
  let (replay_status, replay) = post_delegate(&router, body).await?;
  assert_eq!(replay_status, StatusCode::OK, "{replay}");
  assert_eq!(replay["session_id"], first["session_id"]);
  assert_eq!(replay["run_id"], first["run_id"]);
  assert_eq!(first["thread_id"], first["run_id"]);

  let child_id =
    first["session_id"].as_str().expect("delegate returns a child session id").to_string();
  let run_id = first["run_id"].as_str().expect("delegate returns the first run id").to_string();
  let mut tracked_pid = None;
  settle_until(|| {
    let run = stack.store().read_run_sync(&child_id, &run_id)?;
    if let Some(pid) = run.as_ref().and_then(|record| record.pid)
      && tracked_pid != Some(pid)
    {
      guard.track(pid);
      tracked_pid = Some(pid);
    }
    Ok(run_records::terminal_outcome(&stack.run_events(&child_id)?, &run_id)?.is_some())
  })
  .await?;

  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&child_id)?, &run_id)?,
    Some(RunOutcomeKind::Success)
  );
  assert_eq!(stack.store().child_ids(&parent.id)?, vec![child_id.clone()]);
  assert_eq!(
    stack.run_records(&child_id)?.iter().filter(|record| record.kind == RunKind::Work).count(),
    1
  );
  let card = stack
    .store()
    .load_chat_events_sync(&parent.id)?
    .into_iter()
    .find(|event| {
      event["type"].as_str() == Some(event_types::TASK_DELEGATED)
        && event["child_session_id"].as_str() == Some(child_id.as_str())
    })
    .expect("the parent's chat holds the delegated-task card");
  assert_eq!(card["thread_id"].as_str(), Some(run_id.as_str()));

  // The completed child report schedules manager turns in the background. Wait for the report to be consumed and
  // track each turn's process so a test exit cannot leave one stopped at its launch gate.
  let mut tracked_parent_runs = HashSet::new();
  settle_until(|| {
    let events = stack.run_events(&parent.id)?;
    let runs = stack.run_records(&parent.id)?;
    let mut all_runs_terminal = true;
    for run in &runs {
      if let Some(pid) = run.pid
        && tracked_parent_runs.insert(run.id.clone())
      {
        guard.track(pid);
      }
      if run_records::terminal_outcome(&events, &run.id)?.is_none() {
        all_runs_terminal = false;
      }
    }
    let has_manager_turn = runs.iter().any(|run| run.kind == RunKind::ManagerTurn);
    Ok(
      has_manager_turn
        && all_runs_terminal
        && stack.dispatch.pending_inputs(&parent.id)?.is_empty()
        && !stack.child_reports(&parent.id)?.is_empty(),
    )
  })
  .await?;
  Ok(())
}

/// A failed worker Run reports its durable outcome and evidence once, then archives the stopped worker.
#[tokio::test]
#[ignore = "integration"]
async fn failed_worker_run_reports_to_parent_and_archives_worker() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 17").await?;
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let parent = stack.node("failure-parent", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("failing-worker", Some(&parent.id), TaskProfile::Worker, Some(script_run_spec()))
    .await?;
  stack.queue_run(&worker.id, "run-failed-worker", RunKind::Work).await?;
  // Keep this test focused on report persistence; the parent's later turn has its own execution tests.
  stack.dispatch.set_executor(None);

  let settlement = stack.adapter.execute_run(&worker.id, "run-failed-worker").await?;
  if let Some(pid) =
    stack.store().read_run_sync(&worker.id, "run-failed-worker")?.and_then(|run| run.pid)
  {
    guard.track(pid);
  }

  assert_eq!(settlement.outcome.as_deref(), Some("failed"));
  let reports = child_reports(&stack, &parent.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(reports[0]["result_refs"], json!(["run:run-failed-worker"]));
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  Ok(())
}

/// A completed node holding a queued run gets one closed-task stop request, and a repeated pass records nothing more.
#[tokio::test]
#[ignore = "integration"]
async fn reconcile_settles_a_queued_run_on_a_completed_node_once() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-done", RunKind::Work).await?;
  stack.finish(&worker.id, "run-done", RunOutcomeKind::Success).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  stack.queue_run(&worker.id, "run-queued", RunKind::Work).await?;

  stack.boot().await?;

  let ids = stop_request_ids(&stack.run_events(&worker.id)?, "run-queued");
  assert_eq!(ids, vec![closed_task_stop("run-queued")]);
  let facts = stack.run_events(&worker.id)?.len();
  stack.boot().await?;
  assert_eq!(stop_request_ids(&stack.run_events(&worker.id)?, "run-queued").len(), 1);
  assert_eq!(stack.run_events(&worker.id)?.len(), facts);
  Ok(())
}

/// A claimed queued run re-enters the launch checks at boot and finishes through the worker adapter.
#[tokio::test]
#[ignore = "integration"]
async fn restart_before_launch_requeues_through_the_same_launch_checks() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start(
    r#"printf '%s\n' '{"type":"result","subtype":"success","result":"Synthetic worker finished"}'"#,
  )
  .await?;
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  stack.queue_run(&worker.id, "run-queued", RunKind::Work).await?;
  stack.claim(&worker.id, "run-queued").await?;

  stack.boot().await?;
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-queued")?.is_some())
  })
  .await?;
  let run =
    stack.store().read_run_sync(&worker.id, "run-queued")?.expect("the queued run is recorded");
  assert!(run.pid.is_some(), "the worker launch did not persist its process identity: {run:?}");
  guard.track(run.pid.expect("checked above"));
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-queued")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// A recorded live process is followed, not relaunched, and its result settles the original Run.
#[tokio::test]
#[ignore = "integration"]
async fn restart_after_launch_reattaches_live_process() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  reattach_live_worker_run(&stack, &guard).await
}

/// A server that ends between recording a launch and resuming the spawn gate leaves the process stopped. The next boot's
/// re-attach resumes it, for a worker run and a manager turn, and the run completes once.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattach_resumes_a_process_the_spawn_gate_still_holds() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start(&recovery_support::result_script("report noted")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "done"});

  for (node, kind) in [(&worker, RunKind::Work), (&manager, RunKind::ManagerTurn)] {
    stack.queue_run(&node.id, "run-held", kind).await?;
    let run_dir = stack.store().run_dir(&node.id, "run-held");
    std::fs::create_dir_all(&run_dir)?;
    let raw = run_dir.join(RAW_LOG_NAME);
    std::fs::write(&raw, "")?;
    let mut held = Command::new("/bin/sh")
      .args(["-c", r#"kill -STOP $$; printf '%s\n' "$1" >> "$2""#, "held", &result.to_string()])
      .arg(&raw)
      .env(CHARLIEBOT_HOME_ENV, stack.home.path())
      .process_group(0)
      .spawn()?;
    guard.track(held.id());
    settle_until(|| Ok(identity::read_pid_stat(held.id()).is_some_and(|stat| stat.state == "T")))
      .await?;
    let pid_start = identity::pin_process_identity(held.id())
      .pid_start
      .context("the held process has a stat line")?;
    stack.launch(&node.id, "run-held", held.id(), &pid_start).await?;

    assert_eq!(stack.node_pass(&node.id).await?.resumed, 1);
    settle_until(|| Ok(held.try_wait()?.is_some())).await?;
    stack.wait_terminal(&node.id, "run-held").await?;
    assert_eq!(
      run_records::terminal_outcome(&stack.run_events(&node.id)?, "run-held")?,
      Some(RunOutcomeKind::Success)
    );
    assert_eq!(run_finished_count(&stack, &node.id, "run-held")?, 1);
  }
  Ok(())
}

/// A live run re-attaches on a host with no access key. The re-attach gives its processes no run-token environment, so
/// the missing key does not stop the follow.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_reattach_without_an_access_key_still_follows_the_process() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  std::fs::remove_file(stack.cfg.credentials_file())?;
  reattach_live_worker_run(&stack, &guard).await
}

/// Launches a live worker process, runs the node pass over it, and checks that the follow ends with the process's result
/// on the original Run.
async fn reattach_live_worker_run(stack: &Stack, guard: &ProcessGroupGuard) -> anyhow::Result<()> {
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-live", RunKind::Work).await?;
  stage_raw_result(&stack.store().run_dir(&worker.id, "run-live"), Duration::from_secs(1))?;

  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let identity = identity::pin_process_identity(live.id());
  let pid_start = identity.pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "run-live", live.id(), &pid_start).await?;

  stack.node_pass(&worker.id).await?;
  let key = (worker.id.clone(), "run-live".to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;
  assert!(
    live.try_wait()?.is_none(),
    "the startup node pass returns while the worker process is alive"
  );
  live.kill()?;
  live.wait()?;
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-live")?.is_some())
  })
  .await?;
  settle_until(|| Ok(!stack.adapter.resume_follows().contains(&key))).await?;

  let run =
    stack.store().read_run_sync(&worker.id, "run-live")?.expect("the launched run is recorded");
  assert_eq!(run.pid, Some(live.id()));
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-live")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// A live run whose record names a `backends.pools` id resumes after a restart and settles on its result. The session
/// and the run keep the pool id, as runs recorded before their option became a pool do, and the resume takes the member
/// the pool selects now.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_resumes_a_live_run_recorded_on_a_pool_id() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let worker = stack
    .node_on("worker", None, TaskProfile::Worker, Some(script_run_spec()), DECLARED_POOL_ID)
    .await?;
  let pool_run = RunRecord {
    backend: Some(DECLARED_POOL_ID.to_string()),
    ..queued_run(&worker.id, "run-pool", RunKind::Work)
  };
  stack.register(pool_run).await?;
  stage_raw_result(&stack.store().run_dir(&worker.id, "run-pool"), Duration::from_secs(1))?;

  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let identity = identity::pin_process_identity(live.id());
  let pid_start = identity.pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "run-pool", live.id(), &pid_start).await?;

  let log = LogCapture::default();
  {
    let _capture = log.install();
    stack.node_pass(&worker.id).await?;
  }
  assert!(!log.text().contains("task_recovery_node_failed"), "{}", log.text());
  let key = (worker.id.clone(), "run-pool".to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;
  live.kill()?;
  live.wait()?;
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-pool")?.is_some())
  })
  .await?;
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-pool")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// Acceptance A1(d): a single-model worker whose live run is re-attached and ends on quota reports the model and its
/// recovery time to its parent. The quota failure is the hook's, recorded before the process ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_single_model_run_on_quota_reports_the_model_and_its_recovery_time()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-live", RunKind::Work).await?;

  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let identity = identity::pin_process_identity(live.id());
  let pid_start = identity.pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "run-live", live.id(), &pid_start).await?;
  let resets_at = UtcDateTime::parse("2030-01-02T03:04:00+00:00").expect("a fixed instant parses");
  stack.adapter.record_quota_failure_for_test(&worker.id, "run-live", Some(resets_at));

  stack.node_pass(&worker.id).await?;
  let key = (worker.id.clone(), "run-live".to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;
  live.kill()?;
  live.wait()?;
  settle_until(|| Ok(!stack.adapter.resume_follows().contains(&key))).await?;
  settle_until(|| Ok(stack.child_reports(&manager.id)?.len() == 1)).await?;

  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(
    summary.contains(&format!("pool '{BACKEND_ID}' has no selectable member:"))
      && summary.contains("quota_error, recovers at 2030-01-02T03:04"),
    "{reports:?}"
  );
  Ok(())
}

/// The branch a worktree has checked out, or `HEAD` once its HEAD is detached.
fn checked_out_branch(worktree: &Path) -> anyhow::Result<String> {
  let output = Command::new("git")
    .arg("-C")
    .arg(worktree)
    .args(["rev-parse", "--abbrev-ref", "HEAD"])
    .output()?;
  anyhow::ensure!(output.status.success(), "git rev-parse failed in {}", worktree.display());
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// A kept worktree keeps its task branch while a re-attached review of its work run is live. The restart sends nothing
/// for an earlier successful review of that work run, which the live review supersedes, and the worktree stays on its
/// branch. The live review lands from the same checkout. When it ends, it reports once and the release runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_replay_keeps_a_kept_worktree_on_its_branch_under_a_reattached_review()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let task = TaskSpec { keep_worktree: true, ..implement_spec(&repo.repo) };
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  // A review run records the work run's worktree, as the live review does.
  let review = |run_id: &str| RunRecord {
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.clone()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    review_of_run_id: Some("run-work".to_string()),
    ..queued_run(&worker.id, run_id, RunKind::Review)
  };
  // A launched review carries its start time, which orders it against the live review.
  let started = RunRecord {
    started_at: Some(UtcDateTime::parse("2026-12-16T12:00:00Z")?),
    ..review("review-done")
  };
  stack.register(started).await?;
  stack.finish(&worker.id, "review-done", RunOutcomeKind::Success).await?;

  let live_dir = stack.store().run_dir(&worker.id, "review-live");
  std::fs::create_dir_all(&live_dir)?;
  let assistant = json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "landing"}]}});
  std::fs::write(live_dir.join(RAW_LOG_NAME), format!("{assistant}\n"))?;
  stack.register(review("review-live")).await?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "review-live", live.id(), &pid_start).await?;
  assert_eq!(
    checked_out_branch(&worktree)?,
    branch,
    "the branch is checked out before the restart"
  );

  stack.node_pass(&worker.id).await?;

  let replayed = child_reports(&stack, &manager.id)?;
  assert!(
    replayed.is_empty(),
    "the restart sends nothing for review-done while its later review is live: {replayed:?}"
  );
  assert_eq!(
    checked_out_branch(&worktree)?,
    branch,
    "the replay released the worktree under the live review"
  );

  let mut raw = std::fs::read_to_string(live_dir.join(RAW_LOG_NAME))?;
  raw.push_str("{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"landed\"}\n");
  std::fs::write(live_dir.join(RAW_LOG_NAME), raw)?;
  live.kill()?;
  live.wait()?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, "review-live").await?,
    RunOutcomeKind::Success
  );
  settle_until(|| Ok(checked_out_branch(&worktree)? == "HEAD")).await?;
  let reported = child_reports(&stack, &manager.id)?;
  assert_eq!(reported.len(), 1, "the live review reports once when it ends: {reported:?}");
  Ok(())
}

/// The logins a reattach hold took, as the recovered processes' environments name them, and how many holds are still
/// alive. The lifecycle stands in for the Claude account pool's `/proc/<pid>/environ` reservation.
static REATTACH_LOGINS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static REATTACH_HOLDS_ALIVE: AtomicUsize = AtomicUsize::new(0);

struct ReattachHoldGuard;

impl Drop for ReattachHoldGuard {
  fn drop(&mut self) {
    REATTACH_HOLDS_ALIVE.fetch_sub(1, Ordering::SeqCst);
  }
}

struct ReattachLifecycle;

/// The `CLAUDE_CONFIG_DIR` that process `pid` names in its environment, empty when it names none.
fn environ_login(pid: u32) -> String {
  let data = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
  data
    .split(|byte| *byte == 0)
    .filter_map(|entry| String::from_utf8(entry.to_vec()).ok())
    .find_map(|entry| entry.strip_prefix("CLAUDE_CONFIG_DIR=").map(str::to_string))
    .unwrap_or_default()
}

/// Spawns `/bin/sleep 30` in its own process group with `CLAUDE_CONFIG_DIR` set to `login` and `CHARLIEBOT_HOME` set
/// to `home`, and returns once that login reads back from its environment. `spawn` returns before the kernel finishes
/// the exec: until the new image's environment is laid out, `/proc/<pid>/environ` reads empty, so a pass that reads the
/// login at once sees none.
async fn spawn_login_sleep(login: &str, home: &Path) -> anyhow::Result<Child> {
  let child = Command::new("/bin/sleep")
    .arg("30")
    .env("CLAUDE_CONFIG_DIR", login)
    .env(CHARLIEBOT_HOME_ENV, home)
    .process_group(0)
    .spawn()?;
  let pid = child.id();
  settle_until(|| Ok(environ_login(pid) == login)).await?;
  Ok(child)
}

impl BackendLifecycle for ReattachLifecycle {
  fn reattach_hold(
    &self,
    _cfg: &CharlieBotConfig,
    pid: u32,
    _run_id: &str,
    _keyed: bool,
  ) -> ReattachHold {
    REATTACH_LOGINS.lock().expect("reattach logins mutex is not poisoned").push(environ_login(pid));
    REATTACH_HOLDS_ALIVE.fetch_add(1, Ordering::SeqCst);
    ReattachHold { private: Some(Arc::new(ReattachHoldGuard) as Arc<dyn Any + Send + Sync>) }
  }
}

fn register_reattach_pool(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_pooled_type(registry, "reattach_pool", Arc::new(ReattachLifecycle))
}

/// Registers a pooled backend type with the re-attach fixture's traits and `lifecycle`.
fn register_pooled_type(
  registry: &mut RuntimeHooks,
  type_name: &'static str,
  lifecycle: Arc<dyn BackendLifecycle>,
) -> Result<(), HookError> {
  registry.backend_type(scripted_type(
    type_name,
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
    Some(lifecycle),
  ))
}

/// The logins that the mixed-pool lifecycle's reattach hold read from its processes, in the order the holds were taken.
static MIXED_HOLD_LOGINS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A lifecycle that records the login of each process its reattach hold reads, and takes no hold itself.
struct MixedLifecycle;

impl BackendLifecycle for MixedLifecycle {
  fn reattach_hold(
    &self,
    _cfg: &CharlieBotConfig,
    pid: u32,
    _run_id: &str,
    _keyed: bool,
  ) -> ReattachHold {
    MIXED_HOLD_LOGINS
      .lock()
      .expect("mixed hold logins mutex is not poisoned")
      .push(environ_login(pid));
    ReattachHold::none()
  }
}

fn register_mixed_pool(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_pooled_type(registry, "mixed_pool", Arc::new(MixedLifecycle))
}

/// A live run recorded on a pool whose recorded member and the pool's present pick take different backend types takes
/// its reattach hold from the lifecycle of the member its process runs on, not from the present pick's.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattach_hold_follows_the_recorded_member_not_the_present_pick() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let present = script_option("present-member", "exit 0");
  let recorded = BackendOption {
    backend_type: "mixed_pool".to_string(),
    ..script_option("recorded-member", "exit 0")
  };
  let stack = Stack::start_with_package(
    vec![present, recorded],
    vec!["present-member".to_string(), "recorded-member".to_string()],
    ("mixed_pool", register_mixed_pool),
  )
  .await?;
  let worker = stack
    .node_on("worker", None, TaskProfile::Worker, Some(script_run_spec()), DECLARED_POOL_ID)
    .await?;
  model_pool::set_current_member(&stack.features, &worker.id, "recorded-member").await?;
  let pool_run = RunRecord {
    backend: Some(DECLARED_POOL_ID.to_string()),
    ..queued_run(&worker.id, "run-mixed", RunKind::Work)
  };
  stack.register(pool_run).await?;
  stage_raw_result(&stack.store().run_dir(&worker.id, "run-mixed"), Duration::from_secs(1))?;

  let mut live = spawn_login_sleep("/synthetic/recorded-login", stack.home.path()).await?;
  guard.track(live.id());
  let pid_start = identity::pin_process_identity(live.id()).pid_start.context("a stat line")?;
  stack.launch(&worker.id, "run-mixed", live.id(), &pid_start).await?;

  stack.node_pass(&worker.id).await?;

  let logins = MIXED_HOLD_LOGINS.lock().expect("mixed hold logins mutex is not poisoned").clone();
  assert_eq!(
    logins,
    ["/synthetic/recorded-login"],
    "the hold reads the login of the process the record names"
  );
  live.kill()?;
  live.wait()?;
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-mixed")?.is_some())
  })
  .await?;
  Ok(())
}

/// A boot whose live keyed run and live record-less run each take a login hold from their process's environment
/// before the pass returns, one hold per run, released when the follow ends.
#[tokio::test]
#[ignore = "integration"]
async fn boot_reattach_holds_the_login_each_live_process_environ_names() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let option = BackendOption {
    backend_type: "reattach_pool".to_string(),
    ..script_option(BACKEND_ID, "exit 0")
  };
  let stack = Stack::start_with_package(
    vec![option],
    vec![BACKEND_ID.to_string()],
    ("reattach_pool", register_reattach_pool),
  )
  .await?;
  let mut keyed_spec = script_run_spec();
  keyed_spec.improve_host = Some("remote-test-host".to_string());
  let keyed = stack.node("keyed", None, TaskProfile::Worker, Some(keyed_spec)).await?;
  let plain = stack.node("plain", None, TaskProfile::Worker, Some(script_run_spec())).await?;

  let mut keyed_process = spawn_login_sleep("/synthetic/keyed-login", stack.home.path()).await?;
  guard.track(keyed_process.id());
  let keyed_identity = identity::pin_process_identity(keyed_process.id());
  let mut plain_process = spawn_login_sleep("/synthetic/plain-login", stack.home.path()).await?;
  guard.track(plain_process.id());
  let plain_identity = identity::pin_process_identity(plain_process.id());
  stack.queue_run(&keyed.id, "run-keyed", RunKind::Work).await?;
  stack
    .launch(
      &keyed.id,
      "run-keyed",
      keyed_process.id(),
      &keyed_identity.pid_start.context("a stat line")?,
    )
    .await?;
  stack.queue_run(&plain.id, "run-plain", RunKind::Work).await?;
  stack
    .launch(
      &plain.id,
      "run-plain",
      plain_process.id(),
      &plain_identity.pid_start.context("a stat line")?,
    )
    .await?;

  stack.node_pass(&keyed.id).await?;
  stack.node_pass(&plain.id).await?;

  let mut logins = REATTACH_LOGINS.lock().expect("reattach logins mutex is not poisoned").clone();
  logins.sort();
  assert_eq!(logins, ["/synthetic/keyed-login", "/synthetic/plain-login"]);
  assert_eq!(
    REATTACH_HOLDS_ALIVE.load(Ordering::SeqCst),
    2,
    "each recovered run's hold lives while its follow runs"
  );

  keyed_process.kill()?;
  plain_process.kill()?;
  keyed_process.wait()?;
  plain_process.wait()?;
  settle_until(|| Ok(REATTACH_HOLDS_ALIVE.load(Ordering::SeqCst) == 0))
    .await
    .context("the holds end with their follows")?;
  Ok(())
}

/// A one-time stop of the thread that polls a launch, at a point inside one poll of the launch task. It stands in for
/// the synchronous work a launch can be doing when the server stops.
struct Hold {
  state: Mutex<HoldState>,
  changed: Condvar,
}

struct HoldState {
  entered: bool,
  released: bool,
}

impl Hold {
  const fn new() -> Self {
    Hold {
      state: Mutex::new(HoldState { entered: false, released: false }),
      changed: Condvar::new(),
    }
  }

  /// Block the first caller until `release` and return true; every later call returns false at once.
  fn hold(&self) -> bool {
    let mut state = self.state.lock().expect("hold state is not poisoned");
    if state.entered {
      return false;
    }
    state.entered = true;
    while !state.released {
      state = self.changed.wait(state).expect("hold state is not poisoned");
    }
    true
  }

  fn entered(&self) -> bool {
    self.state.lock().expect("hold state is not poisoned").entered
  }

  /// Clears the state a previous test left, so the next run that reaches the hold blocks again.
  fn reset(&self) {
    let mut state = self.state.lock().expect("hold state is not poisoned");
    state.entered = false;
    state.released = false;
  }

  fn release(&self) {
    self.state.lock().expect("hold state is not poisoned").released = true;
    self.changed.notify_all();
  }
}

/// The launch's backend build, which runs just before `worker_starting`.
static BUILD_HOLD: Hold = Hold::new();
/// The translation of the agent's first raw line, while the agent runs.
static TRANSLATE_HOLD: Hold = Hold::new();
/// Serializes the tests that hold a launch at its first line. They share `TRANSLATE_HOLD`, whose entry a test leaves
/// behind, so each one resets the hold under this lock before its run starts.
static TRANSLATE_HOLD_TESTS: Mutex<()> = Mutex::new(());

fn lock_translate_hold() -> MutexGuard<'static, ()> {
  let serial = TRANSLATE_HOLD_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
  TRANSLATE_HOLD.reset();
  serial
}
/// The backend build of a launch that a SIGTERM stop reaches past its stop check, before its agent starts.
static REFUSED_BUILD_HOLD: Hold = Hold::new();
const HELD_BUILD_TYPE: &str = "held_build";
const HELD_TRANSLATE_TYPE: &str = "held_translate";
const HELD_REFUSED_TYPE: &str = "held_refused";

/// Where a held backend stops at its hold.
#[derive(Clone, Copy)]
enum HoldPoint {
  Build,
  Translate,
}

/// A `/bin/sh` backend over its option's script, whose factory or translator stops at `hold`.
struct HeldFactory {
  hold: &'static Hold,
  point: HoldPoint,
}

impl BackendFactory for HeldFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("a held backend requires an option")?;
    let script =
      option.type_fields.get("script").and_then(serde_yaml::Value::as_str).context("no script")?;
    let translate_hold = match self.point {
      HoldPoint::Build => {
        self.hold.hold();
        None
      }
      HoldPoint::Translate => Some(self.hold),
    };
    Ok(Box::new(HeldBackend { script: script.to_string(), translate_hold }))
  }
}

struct HeldBackend {
  script: String,
  translate_hold: Option<&'static Hold>,
}

impl AgentBackend for HeldBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()])
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(HeldTranslate(self.translate_hold))
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

/// Translates each raw line to itself, except the line that waited at the hold: that one yields no event, so the
/// follow's next await after it is the raw log's metadata read, a blocking-pool call.
struct HeldTranslate(Option<&'static Hold>);

impl Translate for HeldTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    if self.0.is_some_and(Hold::hold) {
      return Ok(Vec::new());
    }
    Ok(vec![raw])
  }
}

fn held_type(type_name: &'static str, factory: HeldFactory) -> BackendTypeRegistration {
  BackendTypeRegistration {
    type_name,
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(factory),
    lifecycle: None,
    translate_fallback: false,
  }
}

fn register_held_types(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(held_type(
    HELD_BUILD_TYPE,
    HeldFactory { hold: &BUILD_HOLD, point: HoldPoint::Build },
  ))?;
  registry.backend_type(held_type(
    HELD_REFUSED_TYPE,
    HeldFactory { hold: &REFUSED_BUILD_HOLD, point: HoldPoint::Build },
  ))?;
  registry.backend_type(held_type(
    HELD_TRANSLATE_TYPE,
    HeldFactory { hold: &TRANSLATE_HOLD, point: HoldPoint::Translate },
  ))
}

/// The server's runtime (`charliebot-server` `run_server`).
fn server_runtime() -> anyhow::Result<Runtime> {
  Ok(Builder::new_multi_thread().enable_all().build()?)
}

/// Release `hold` once the let-go has aborted the launches (`launches_let_go_for_test`). The let-go waits for a held
/// launch to end, so the release cannot wait for the let-go to finish. A release by clock could come before the abort
/// under load, and a launch released first is not cut by the let-go.
fn release_after_let_go(hold: &'static Hold, adapter: Arc<TaskExecutionAdapter>) -> JoinHandle<()> {
  std::thread::spawn(move || {
    let deadline = Instant::now() + TEST_DEADLINE;
    while !adapter.launches_let_go_for_test() {
      assert!(Instant::now() < deadline, "the let-go did not begin before the test deadline");
      std::thread::sleep(Duration::from_millis(1));
    }
    hold.release();
  })
}

/// A worker under a manager whose input the stack dispatched, as a trigger that the boot recovers dispatches it. The
/// run's launch is in flight, or refused when the dispatch came after the let-go.
struct DispatchedWorker {
  stack: Stack,
  manager_id: String,
  worker_id: String,
  run_id: String,
}

/// A worker under a manager, whose first input the stack admitted and no dispatch has run yet.
struct AdmittedWorker {
  stack: Stack,
  manager_id: String,
  worker_id: String,
}

/// Admit a worker's first input on a stack whose one option is `backend_type` running `script`.
async fn admitted_worker(
  backend_type: &str,
  script: &str,
  spec: TaskSpec,
) -> anyhow::Result<AdmittedWorker> {
  let option =
    BackendOption { backend_type: backend_type.to_string(), ..script_option(BACKEND_ID, script) };
  let stack = Stack::start_with_package(
    vec![option],
    vec![BACKEND_ID.to_string()],
    ("test.held_backends", register_held_types),
  )
  .await?;
  test_access_key(&stack)?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(spec)).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  Ok(AdmittedWorker { stack, manager_id: manager.id, worker_id: worker.id })
}

/// Dispatch a worker's first input on a stack whose one option is `backend_type` running `script`. With `after_let_go`
/// the stack's let-go step runs first, as a dispatch that comes once the server's stop has begun.
async fn dispatched_worker(
  backend_type: &str,
  script: &str,
  after_let_go: bool,
) -> anyhow::Result<DispatchedWorker> {
  let AdmittedWorker { stack, manager_id, worker_id } =
    admitted_worker(backend_type, script, script_run_spec()).await?;
  if after_let_go {
    recovery::let_go_step(Arc::clone(&stack.adapter)).await?;
  }
  let decision = stack.dispatch.dispatch_pending(&worker_id).await?;
  let run_id = decision["run_id"]
    .as_str()
    .with_context(|| format!("the dispatch names no run: {decision}"))?;
  Ok(DispatchedWorker { stack, manager_id, worker_id, run_id: run_id.to_string() })
}

/// Stop the server the way SIGINT does: the signal cancels the startup stop, and after the services stop come the
/// let-go step and the runtime's drop. The hold is released once the let-go has aborted the launches, which the let-go's
/// own wait on a held launch needs. The released launch sees the abort only at an await that is not yet ready, so the
/// cancelled startup stop is what keeps it from starting its agent when every await up to the start is ready.
fn stop_server(runtime: Runtime, stack: &Stack, hold: &'static Hold) -> anyhow::Result<()> {
  stack.features.services.startup_stop.cancel();
  let releaser = release_after_let_go(hold, stack.adapter.clone());
  runtime.block_on(recovery::let_go_step(Arc::clone(&stack.adapter)))?;
  drop(runtime);
  releaser.join().expect("the hold releaser does not panic");
  Ok(())
}

/// Wait until a launch has entered `hold`, polling from the block-on thread instead of awaiting a timer.
///
/// The hold blocks a runtime worker, and while it is held this runtime can stop firing timers: the other workers
/// park waiting for the runtime's shared driver, so a `tokio::time::sleep` in the block-on future never wakes. The
/// poll here needs no timer, and the launch task runs on a worker, so blocking this thread does not stop it.
fn wait_entered(hold: &'static Hold) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while !hold.entered() {
    anyhow::ensure!(Instant::now() < deadline, "the hold was not entered before the test deadline");
    std::thread::sleep(Duration::from_millis(20));
  }
  Ok(())
}

/// The durable facts a cut launch leaves, which the next boot reads: no terminal fact, no error event in the run's
/// events log, no report to the parent, no close, and an open task.
fn assert_cut_launch_facts(cut: &DispatchedWorker) -> anyhow::Result<()> {
  let DispatchedWorker { stack, manager_id, worker_id, run_id } = cut;
  let facts = stack.run_events(worker_id)?;
  assert_eq!(
    run_records::terminal_outcome(&facts, run_id)?,
    None,
    "the cut run has no terminal fact"
  );
  assert_eq!(child_reports(stack, manager_id)?.len(), 0, "the cut run reports nothing");
  assert_eq!(closes_of(stack, worker_id)?, 0, "the cut run closes nothing");
  assert_eq!(stack.store().task_state(worker_id)?, "open");
  let events_log = stack.store().run_dir(worker_id, run_id).join(run_records::RUN_EVENTS_NAME);
  let error_events = std::fs::read_to_string(&events_log)
    .unwrap_or_default()
    .lines()
    .filter(|line| serde_json::from_str::<Value>(line).is_ok_and(|event| event["type"] == "error"))
    .count();
  assert_eq!(error_events, 0, "the cut run's events log records no failure");
  Ok(())
}

/// The next server boot on the cut stack's home, with `scripts` behind its one option: the boot pass, then the cut run's
/// end and the parent's turn on the run's report.
async fn boot_after_cut(
  cut: &DispatchedWorker,
  scripts: &Scripts,
  guard: &ProcessGroupGuard,
  before_end: impl FnOnce(&PassCounters) -> anyhow::Result<()>,
) -> anyhow::Result<Stack> {
  let next = Stack::start_on_home(
    Arc::clone(&cut.stack.home),
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let counters = next.boot().await?;
  before_end(&counters)?;
  assert_eq!(
    wait_for_run(&next, guard, &cut.worker_id, &cut.run_id).await?,
    RunOutcomeKind::Success
  );
  settle_until(|| Ok(!run_ids_of_kind(&next, &cut.manager_id, RunKind::ManagerTurn)?.is_empty()))
    .await?;
  settle_manager(&next, &cut.manager_id).await?;
  let reports = child_reports(&next, &cut.manager_id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  assert_eq!(next.run_records(&cut.worker_id)?.len(), 1, "the next boot registers no second run");
  Ok(next)
}

/// A launch that the server's stop cuts before its agent starts, while the launch is still inside one poll. The let-go
/// cancels it, or the runner refuses the start once the stop began. Either way the run keeps no process, no end and no
/// terminal fact, and its task stays open. The next boot's dispatch launches the same run (`reconcile_node` step 4).
#[test]
#[ignore = "integration"]
fn a_launch_the_stop_cuts_before_its_agent_starts_runs_at_the_next_boot() -> anyhow::Result<()> {
  let runtime = server_runtime()?;
  let cut = runtime.block_on(async {
    let cut = dispatched_worker(HELD_BUILD_TYPE, &result_script("never runs"), false).await?;
    wait_entered(&BUILD_HOLD)?;
    anyhow::Ok(cut)
  })?;
  stop_server(runtime, &cut.stack, &BUILD_HOLD)?;

  let run = cut
    .stack
    .store()
    .read_run_sync(&cut.worker_id, &cut.run_id)?
    .context("the cut run is recorded")?;
  assert_eq!(
    (run.pid, run.started_at, run.ended_at, run.exit_code),
    (None, None, None, None),
    "{run:?}"
  );
  assert_cut_launch_facts(&cut)?;

  server_runtime()?.block_on(async {
    let guard = ProcessGroupGuard::new();
    let scripts = Scripts::new(vec![result_script("relaunched"), result_script("report noted")]);
    let next = boot_after_cut(&cut, &scripts, &guard, |_| Ok(())).await?;
    let run =
      next.store().read_run_sync(&cut.worker_id, &cut.run_id)?.context("the run is recorded")?;
    assert!(run.pid.is_some(), "the next boot launched the cut run: {run:?}");
    anyhow::Ok(())
  })
}

/// A launch requested after the let-go began starts no task. Its run keeps the state a launch leaves when its cancel
/// arrives before its first step: the run registered with its input claimed, no process, no terminal fact, and an open
/// task. The next boot's dispatch launches it once.
#[test]
#[ignore = "integration"]
fn a_launch_requested_after_the_let_go_runs_once_at_the_next_boot() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _capture = log.install();
  let runtime = server_runtime()?;
  let refused =
    runtime.block_on(dispatched_worker(BACKEND_TYPE, &result_script("never runs"), true))?;
  drop(runtime);
  let logged = log.text();
  assert!(
    logged.contains("run_launch_after_stop"),
    "the launch after the let-go was not refused: {logged}"
  );

  let run = refused
    .stack
    .store()
    .read_run_sync(&refused.worker_id, &refused.run_id)?
    .context("the refused run is recorded")?;
  assert_eq!(
    (run.pid, run.started_at, run.ended_at, run.exit_code),
    (None, None, None, None),
    "{run:?}"
  );
  assert!(!run.input_event_ids.is_empty(), "the refused run keeps its claimed input: {run:?}");
  assert_cut_launch_facts(&refused)?;

  server_runtime()?.block_on(async {
    let guard = ProcessGroupGuard::new();
    let scripts =
      Scripts::new(vec![result_script("launched at the next boot"), result_script("report noted")]);
    boot_after_cut(&refused, &scripts, &guard, |_| Ok(())).await?;
    anyhow::Ok(())
  })
}

/// A launch whose agent runs when the server stops. The cancel leaves the agent running, with its process
/// identity recorded and no terminal fact. The next boot re-attaches the run, and
/// the agent's own result ends it (`reconcile_node` step 2).
#[test]
#[ignore = "integration"]
fn a_launch_the_stop_cuts_while_its_agent_runs_is_reattached_at_the_next_boot() -> anyhow::Result<()>
{
  let _serial = lock_translate_hold();
  let release = tempfile::tempdir()?;
  let release_file = release.path().join("release");
  let script = format!(
    "printf '%s\\n' '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; {}",
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}}),
    release_file.display(),
    result_script("finished after the restart"),
  );
  let runtime = server_runtime()?;
  let cut = runtime.block_on(async {
    let cut = dispatched_worker(HELD_TRANSLATE_TYPE, &script, false).await?;
    wait_entered(&TRANSLATE_HOLD)?;
    anyhow::Ok(cut)
  })?;
  let guard = ProcessGroupGuard::new();
  let run = cut
    .stack
    .store()
    .read_run_sync(&cut.worker_id, &cut.run_id)?
    .context("the cut run is recorded")?;
  let pid = run.pid.context("the agent's identity is recorded before its first line")?;
  guard.track(pid);
  stop_server(runtime, &cut.stack, &TRANSLATE_HOLD)?;

  let run = cut
    .stack
    .store()
    .read_run_sync(&cut.worker_id, &cut.run_id)?
    .context("the cut run is recorded")?;
  assert_eq!(run.pid, Some(pid));
  assert!(run.started_at.is_some() && run.ended_at.is_none() && run.exit_code.is_none(), "{run:?}");
  let pid_start = run.pid_start.clone().context("the cut run records its start tick")?;
  let stat = identity::read_pid_stat(pid).filter(|stat| stat.pid_start == pid_start);
  assert!(stat.is_some_and(|stat| !stat.has_ended()), "the agent keeps running after the stop");
  assert_cut_launch_facts(&cut)?;

  server_runtime()?.block_on(async {
    let scripts = Scripts::new(vec![result_script("report noted")]);
    let next = boot_after_cut(&cut, &scripts, &guard, |counters| {
      assert_eq!(counters.resumed, 1, "the live run is re-attached: {counters:?}");
      std::fs::write(&release_file, "")?;
      Ok(())
    })
    .await?;
    let run =
      next.store().read_run_sync(&cut.worker_id, &cut.run_id)?.context("the run is recorded")?;
    assert_eq!(run.pid, Some(pid), "the re-attached run keeps its agent");
    anyhow::Ok(())
  })
}

/// The boot half: a terminal run whose end metadata is empty is repaired from its raw log's last write, once.
#[tokio::test]
#[ignore = "integration"]
async fn boot_reconcile_repairs_a_half_written_end_record_from_the_raw_log() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-half-written", RunKind::Work).await?;
  stack.finish(&worker.id, "run-half-written", RunOutcomeKind::Success).await?;
  half_write_end_record(&stack, &worker.id, "run-half-written")?;
  let raw_mtime = stage_raw_result(
    &stack.store().run_dir(&worker.id, "run-half-written"),
    Duration::from_secs(1800),
  )?;

  stack.boot().await?;

  let run =
    stack.store().read_run_sync(&worker.id, "run-half-written")?.expect("the run is recorded");
  let ended_at = run.ended_at.expect("the boot pass fills the end time");
  let expected = OffsetDateTime::from(raw_mtime);
  let delta = ended_at.into_inner() - expected;
  assert!(
    delta.abs() < time::Duration::seconds(1),
    "ended_at {ended_at:?} is not the raw log's last write {expected}"
  );
  assert_eq!(run.exit_code, Some(0), "the raw log's successful result event");
  Ok(())
}

/// A repeated finish fills the empty end fields of a terminal run and moves no value that is already written.
#[tokio::test]
#[ignore = "integration"]
async fn repeat_finish_fills_only_empty_end_metadata() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-half", RunKind::Work).await?;
  stack.finish(&worker.id, "run-half", RunOutcomeKind::Success).await?;
  half_write_end_record(&stack, &worker.id, "run-half")?;

  let ended = UtcDateTime::parse("2026-10-18T10:00:00Z")?;
  let first_repeat = RunOutcome {
    outcome: RunOutcomeKind::Failed,
    input_event_ids: Vec::new(),
    exit_code: Some(-1),
    ended_at: Some(ended),
    error: None,
  };
  stack.dispatch.finish_run(&worker.id, "run-half", first_repeat).await?;
  let run = stack.store().read_run_sync(&worker.id, "run-half")?.expect("the run is recorded");
  assert_eq!(run.ended_at, Some(ended));
  assert_eq!(run.exit_code, Some(-1));
  let outcome = run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-half")?;
  assert_eq!(outcome, Some(RunOutcomeKind::Success), "the first outcome never moves");

  let later = UtcDateTime::parse("2026-10-18T10:01:00Z")?;
  let second_repeat = RunOutcome {
    outcome: RunOutcomeKind::Failed,
    input_event_ids: Vec::new(),
    exit_code: Some(-2),
    ended_at: Some(later),
    error: None,
  };
  stack.dispatch.finish_run(&worker.id, "run-half", second_repeat).await?;
  let run = stack.store().read_run_sync(&worker.id, "run-half")?.expect("the run is recorded");
  assert_eq!(run.ended_at, Some(ended), "a complete end record changes nothing");
  assert_eq!(run.exit_code, Some(-1));
  Ok(())
}

/// Only ENOSPC and EDQUOT enter the retry, wherever they sit on the error's chain. Rust errors have a source chain and
/// no context chain, and they cannot form a cycle, so the cycle case has no counterpart here.
#[test]
fn is_out_of_space_error_walks_the_cause_chain() {
  let enospc = std::io::Error::from_raw_os_error(libc::ENOSPC);
  let edquot = std::io::Error::from_raw_os_error(libc::EDQUOT);
  assert!(is_out_of_space_error(&enospc));
  assert!(is_out_of_space_error(&edquot));
  assert!(!is_out_of_space_error(&std::io::Error::from_raw_os_error(libc::EACCES)));
  let wrapped = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC))
    .context("the landing failed");
  assert!(is_out_of_space_error(wrapped.as_ref()));
  let deep = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EDQUOT))
    .context("the inner wrap")
    .context("the outer wrap");
  assert!(is_out_of_space_error(deep.as_ref()));
  let plain = anyhow::anyhow!("landing failed");
  assert!(!is_out_of_space_error(plain.as_ref()));
}

/// A launched worker run whose process died unseen drains from its raw log and lands the durable result.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_worker_run_lands_its_result_and_raw_end_time() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-drained", RunKind::Work).await?;
  stack.launch(&worker.id, "run-drained", 424_901, "1-424000").await?;
  let raw_mtime =
    stage_raw_result(&stack.store().run_dir(&worker.id, "run-drained"), Duration::from_secs(3600))?;

  stack.node_pass(&worker.id).await?;
  // The drain's follow lands the end after the pass returns.
  stack.wait_terminal(&worker.id, "run-drained").await?;
  let run =
    stack.store().read_run_sync(&worker.id, "run-drained")?.expect("the drained run is recorded");
  let ended_at = run.ended_at.expect("the drain lands an end time").into_inner();
  assert!((ended_at - OffsetDateTime::from(raw_mtime)).abs() < time::Duration::seconds(1));
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-drained")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// A dead work run and a dead manager turn whose raw logs end without a result record that their process ended unseen,
/// ahead of the stderr tail, and the work run's parent hears the same text.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_run_without_a_result_records_that_its_process_ended_unseen() -> anyhow::Result<()>
{
  const INFO: &str = "INFO synthetic progress line";
  let stack = Stack::start(&recovery_support::result_script("report noted")).await?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&parent.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  for (node, kind, stderr) in
    [(&worker, RunKind::Work, Some(INFO)), (&manager, RunKind::ManagerTurn, None)]
  {
    stack.queue_run(&node.id, "run-unseen", kind).await?;
    stack.launch(&node.id, "run-unseen", DEAD_PID, DEAD_PID_START).await?;
    let run_dir = stack.store().run_dir(&node.id, "run-unseen");
    std::fs::create_dir_all(&run_dir)?;
    std::fs::write(
      run_dir.join(RAW_LOG_NAME),
      "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
    )?;
    if let Some(stderr) = stderr {
      std::fs::write(run_dir.join(run_records::STDERR_LOG_NAME), format!("{stderr}\n"))?;
    }

    stack.node_pass(&node.id).await?;
    assert_eq!(stack.wait_terminal(&node.id, "run-unseen").await?, RunOutcomeKind::Failed);
    let run = stack.store().read_run_sync(&node.id, "run-unseen")?.expect("the run is recorded");
    let error = run.error.expect("the unseen end records an error");
    assert!(error.starts_with(UNWATCHED_END), "{kind:?}: {error}");
    if let Some(stderr) = stderr {
      assert!(error.ends_with(stderr), "{kind:?}: {error}");
    }
  }
  settle_until(|| Ok(!stack.child_reports(&parent.id)?.is_empty())).await?;
  let summary = stack.child_reports(&parent.id)?[0]["summary"].to_string();
  assert!(summary.contains(UNWATCHED_END), "{summary}");
  Ok(())
}

/// A captured run whose supervisor stored no wait status reports the unseen end, not the backend's account of an exit
/// code it never had.
#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_recovery_without_a_wait_status_records_the_unseen_end() -> anyhow::Result<()>
{
  use charliebot_agents::transport::final_stdout;
  let mut option = script_option("capture", "exit 0");
  option.type_fields.insert("final_stdout".into(), true.into());
  let stack = Stack::start_with(
    vec![script_option(BACKEND_ID, "exit 0"), option],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let node = stack.node("captured", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack
    .register(RunRecord {
      backend: Some("capture".into()),
      model: Some("capture-model".into()),
      ..synthetic_run(&node.id, "captured", RunKind::Work)
    })
    .await?;
  stack.launch(&node.id, "captured", DEAD_PID, DEAD_PID_START).await?;
  let directory = stack.store().run_dir(&node.id, "captured");
  std::fs::create_dir_all(&directory)?;
  let spec = SpawnSpec::new(
    "/bin/true",
    Vec::new(),
    Some(directory.clone()),
    HashMap::new(),
    None,
    SessionCgroupConfig::disabled(),
  );
  final_stdout::prepare(&spec, &directory, &LaunchArgs::default(), None)?;

  stack.node_pass(&node.id).await?;
  assert_eq!(stack.wait_terminal(&node.id, "captured").await?, RunOutcomeKind::Failed);
  let run = stack.store().read_run_sync(&node.id, "captured")?.expect("the run is recorded");
  let error = run.error.expect("the unseen end records an error");
  assert!(error.starts_with(UNWATCHED_END), "{error}");
  assert!(!error.contains("exited -1"), "{error}");
  Ok(())
}

// ---------------------------------------------------------------------------
// Reboot-cut runs
// ---------------------------------------------------------------------------

/// The host boot time the reboot tests pin through the test seam. It stays far in the past, so a
/// run that launches now is always after it and every other test's liveness verdict is unchanged.
const REBOOT_TEST_BOOT: &str = "2020-01-01T00:00:00Z";
/// The launch time of a run the reboot cut: before the pinned boot, so its unseen end is the
/// reboot's.
const REBOOT_TEST_STARTED: &str = "2019-06-01T00:00:00Z";

/// Pin the boot time `read_host_boot_time` answers for the rest of this test process. The pinned
/// value is fixed, so parallel tests that never set it read the same past boot and judge every
/// run they launch as current-boot, exactly as the host's real boot does.
fn pin_reboot_boot() {
  charliebot_core::proc_identity::set_host_boot_time_override(
    UtcDateTime::parse(REBOOT_TEST_BOOT).expect("the pinned boot parses").into_inner(),
  );
}

/// A run record launched before the pinned boot.
fn reboot_cut_record(session_id: &str, run_id: &str, kind: RunKind) -> anyhow::Result<RunRecord> {
  Ok(RunRecord {
    started_at: Some(UtcDateTime::parse(REBOOT_TEST_STARTED)?),
    ..queued_run(session_id, run_id, kind)
  })
}

/// Persist `run`, record its dead pid as the reboot left it, and stage a raw log that holds no
/// result: the shape the drain of a reboot-cut run reads.
async fn launch_reboot_cut_run(stack: &Stack, run: RunRecord) -> anyhow::Result<RunRecord> {
  let session_id = run.session_id.clone();
  let run_id = run.id.clone();
  stack.register(run).await?;
  stack.launch(&session_id, &run_id, DEAD_PID, DEAD_PID_START).await?;
  let run_dir = stack.store().run_dir(&session_id, &run_id);
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(
    run_dir.join(RAW_LOG_NAME),
    "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
  )?;
  Ok(stack.store().read_run_sync(&session_id, &run_id)?.expect("the launched run is recorded"))
}

/// The run whose record names `stopped` in `retry_of_run_id`: the outside stop's continuation.
fn continuation_of_run(
  stack: &Stack,
  session_id: &str,
  stopped: &str,
) -> anyhow::Result<RunRecord> {
  stack
    .store()
    .list_run_records_sync(session_id)?
    .into_iter()
    .find(|run| run.retry_of_run_id.as_deref() == Some(stopped))
    .with_context(|| format!("run {stopped} has no continuation"))
}

/// Backdate a run's `started_at` to the reboot era, as a second reboot leaves it: the record then
/// names a launch before the pinned boot, so the next drain reads its end as the reboot's.
fn backdate_started_at(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  let path = stack.store().run_metadata_path(session_id, run_id);
  let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
  record["started_at"] = Value::String(REBOOT_TEST_STARTED.to_string());
  std::fs::write(&path, serde_json::to_string(&record)?)?;
  Ok(())
}

/// The launch text a run persisted when its launch composed its prompt.
fn launch_text(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<String> {
  Ok(std::fs::read_to_string(
    stack.store().run_dir(session_id, run_id).join(run_records::LAUNCH_TEXT_FILENAME),
  )?)
}

/// A worker run the host's reboot cut continues once in its own task, worktree and conversation:
/// the drain records the unseen end, the continuation launches with the reboot note, and the
/// parent gets the continuation's outcome, never a failure for the cut run.
#[tokio::test]
#[ignore = "integration"]
async fn a_reboot_cut_work_run_continues_once_in_its_task() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("resumed")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-cut").await?, RunOutcomeKind::Failed);
  let cut = stack.store().read_run_sync(&worker.id, "run-cut")?.expect("the cut run is recorded");
  assert!(
    cut.error.expect("the unseen end records an error").starts_with(UNWATCHED_END),
    "the drained end keeps the unwatched-end text"
  );

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some("run-cut")),
    )
  })
  .await?;
  let continued = continuation_of_run(&stack, &worker.id, "run-cut")?;
  assert_eq!(
    continued.id,
    TaskExecutionAdapter::outside_stop_continuation_id(&worker.id, "run-cut"),
    "the continuation id is the outside stop's"
  );
  assert_eq!(
    stack.wait_terminal(&worker.id, &continued.id).await?,
    RunOutcomeKind::Success,
    "{}",
    continued.error.as_deref().unwrap_or_default()
  );
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    2,
    "one continuation, no more"
  );

  settle_until(|| Ok(!child_reports(&stack, &manager.id)?.is_empty())).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert!(
    !reports.iter().any(|report| report["outcome"] == "failed"),
    "the parent gets no failure report for the cut run: {reports:?}"
  );
  assert!(
    launch_text(&stack, &worker.id, &continued.id)?.contains("rebooted"),
    "the continuation's prompt states the reboot"
  );
  Ok(())
}

/// A review run the host's reboot cut continues once: the continuation is the review of the same
/// head, and no second review of it runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_reboot_cut_review_run_continues_and_reviews_the_head_once() -> anyhow::Result<()> {
  pin_reboot_boot();
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start(&result_script("reviewed")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;

  let review_id = control_events::stable_run_id(&worker.id, "review:run-work:1");
  let review = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.clone()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    work_commits: Some(1),
    ..reboot_cut_record(&worker.id, &review_id, RunKind::Review)?
  };
  launch_reboot_cut_run(&stack, review).await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &review_id).await?, RunOutcomeKind::Failed);

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some(review_id.as_str())),
    )
  })
  .await?;
  let continued = continuation_of_run(&stack, &worker.id, &review_id)?;
  assert_eq!(continued.kind, RunKind::Review);
  assert_eq!(continued.review_of_run_id.as_deref(), Some("run-work"));
  let outcome = stack.wait_terminal(&worker.id, &continued.id).await?;
  let continued =
    stack.store().read_run_sync(&worker.id, &continued.id)?.expect("the continuation is recorded");
  assert_eq!(outcome, RunOutcomeKind::Success, "{}", continued.error.as_deref().unwrap_or(""));

  settle_until(|| Ok(!child_reports(&stack, &manager.id)?.is_empty())).await?;
  stack.node_pass(&worker.id).await?;
  let reviews = run_ids_of_kind(&stack, &worker.id, RunKind::Review)?;
  assert_eq!(
    reviews.len(),
    2,
    "the cut review and its continuation are the only reviews of the head: {reviews:?}"
  );
  Ok(())
}

/// A trigger that fires while the reboot-cut run waits for its drain goes to the continuation, which
/// carries the trigger's text: one run goes on, not two.
#[tokio::test]
#[ignore = "integration"]
async fn a_reboot_cut_run_takes_a_pending_trigger_into_its_continuation() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("resumed")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  let trigger = stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "the trigger fired: check the deploy",
      "system",
      json!({}),
    )
    .await?;
  let trigger_id = trigger["id"].as_str().expect("an admitted input has an id").to_string();
  let cut = reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?;
  stack.register(cut).await?;
  stack.launch(&worker.id, "run-cut", DEAD_PID, DEAD_PID_START).await?;
  let run_dir = stack.store().run_dir(&worker.id, "run-cut");
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(
    run_dir.join(RAW_LOG_NAME),
    "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
  )?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-cut").await?, RunOutcomeKind::Failed);

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some("run-cut")),
    )
  })
  .await?;
  let continued = continuation_of_run(&stack, &worker.id, "run-cut")?;
  assert_eq!(stack.wait_terminal(&worker.id, &continued.id).await?, RunOutcomeKind::Success);

  let continued =
    stack.store().read_run_sync(&worker.id, &continued.id)?.expect("the continuation is recorded");
  assert!(
    continued.input_event_ids.contains(&trigger_id),
    "the continuation carries the trigger's input: {:?}",
    continued.input_event_ids
  );
  assert!(
    launch_text(&stack, &worker.id, &continued.id)?.contains("the trigger fired"),
    "the continuation's prompt carries the trigger's text"
  );
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 2, "one run goes on, not two");
  Ok(())
}

/// A stop request recorded for the cut run before the drain keeps its end final: the run ends
/// interrupted and nothing continues it.
#[tokio::test]
#[ignore = "integration"]
async fn a_reboot_cut_run_with_a_stop_request_is_not_continued() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;
  stack.store().request_stop(&worker.id, "run-cut", "operator-stop").await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-cut").await?, RunOutcomeKind::Interrupted);

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .all(|run| run.retry_of_run_id.is_none()),
    )
  })
  .await?;
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A stop request that lands after the drain's finish and before the continuation starts is
/// honored: the cut run stays failed and no continuation exists.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_between_the_drain_and_the_continuation_is_honored() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;

  let gate = stack.adapter.hold_run_end_for_test("run-cut", RunEndPoint::AfterFinish);
  stack.node_pass(&worker.id).await?;
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  let stop = stack.store().request_stop(&worker.id, "run-cut", "operator-stop").await?;
  assert!(stop.stop_requested, "a stop after the finish is recorded while no continuation exists");
  assert_eq!(stop.outcome, Some(RunOutcomeKind::Failed));
  gate.released.notify_one();
  assert_eq!(stack.wait_terminal(&worker.id, "run-cut").await?, RunOutcomeKind::Failed);

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .all(|run| run.retry_of_run_id.is_none()),
    )
  })
  .await?;
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// The boot pass replays a node while the drain's follow is still between the cut run's finish and its
/// continuation: the replay must not report the cut run, and no second run takes the pending input.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_before_the_continuation_exists_leaves_the_cut_run_to_it() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("resumed")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;

  let gate = stack.adapter.hold_run_end_for_test("run-cut", RunEndPoint::AfterFinish);
  stack.node_pass(&worker.id).await?;
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  stack
    .dispatch
    .admit_input(
      &worker.id,
      event_types::SCHEDULED_TRIGGER,
      "the trigger fired: check the deploy",
      "system",
      json!({}),
    )
    .await?;
  stack.dispatch.dispatch_pending(&worker.id).await?;
  stack.node_pass(&worker.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  let runs = stack.store().list_run_records_sync(&worker.id)?;
  let state = stack.store().task_state(&worker.id)?;
  gate.released.notify_one();
  assert!(reports.is_empty(), "no report before the continuation: {reports:?} state={state}");
  assert_eq!(runs.len(), 1, "no other run starts");
  assert_eq!(state, "open");
  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some("run-cut")),
    )
  })
  .await?;
  Ok(())
}

/// Cut the record back to what it holds between the finish's terminal fact and its record write, while
/// the drain holds the end; replay the node; then put the record back.
async fn replay_before_the_record_write(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<()> {
  let path = stack.store().run_metadata_path(session_id, run_id);
  let finished = std::fs::read_to_string(&path)?;
  let mut record: Value = serde_json::from_str(&finished)?;
  for field in ["ended_at", "exit_code", "error"] {
    record[field] = Value::Null;
  }
  std::fs::write(&path, serde_json::to_string(&record)?)?;
  stack.node_pass(session_id).await?;
  let after = stack.store().read_run_sync(session_id, run_id)?.expect("the cut run is recorded");
  assert!(after.ended_at.is_none(), "the replay leaves the record to the drain's end");
  std::fs::write(&path, finished)?;
  Ok(())
}

/// Start a node pass, hold its replay before it reads the facts, and let the drain go on to `until`.
/// A replay that listed the records before this point holds a list from before the finish.
async fn replay_across_the_finish(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  until: impl AsyncFnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  let finish = stack.adapter.hold_run_end_for_test(run_id, RunEndPoint::BeforeFinish);
  let replay = stack.adapter.hold_run_end_for_test(session_id, RunEndPoint::ReplayBeforeFacts);
  let pass = stack.node_pass(session_id);
  let steps = async {
    tokio::time::timeout(Duration::from_secs(30), replay.reached.notified()).await?;
    tokio::time::timeout(Duration::from_secs(30), finish.reached.notified()).await?;
    finish.released.notify_one();
    until().await?;
    replay.released.notify_one();
    anyhow::Ok(())
  };
  tokio::try_join!(pass, steps)?;
  Ok(())
}

/// The cut run has its one continuation, the parent holds no report and the task is open.
fn assert_continued_and_unreported(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
) -> anyhow::Result<()> {
  let reports = child_reports(stack, manager_id)?;
  assert!(reports.is_empty(), "the cut run is not reported: {reports:?}");
  assert_eq!(stack.store().list_run_records_sync(worker_id)?.len(), 2, "one continuation");
  assert_eq!(stack.store().task_state(worker_id)?, "open");
  Ok(())
}

/// Track the live continuation of `run-cut`, so the test's end kills its process.
async fn track_continuation(
  stack: &Stack,
  worker_id: &str,
  guard: &ProcessGroupGuard,
) -> anyhow::Result<()> {
  let id = TaskExecutionAdapter::outside_stop_continuation_id(worker_id, "run-cut");
  settle_until(|| {
    Ok(stack.store().read_run_sync(worker_id, &id)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let pid = stack.store().read_run_sync(worker_id, &id)?.and_then(|run| run.pid);
  guard.track(pid.expect("the continuation records its pid"));
  Ok(())
}

/// The replay reads the drain's terminal fact before the drain wrote the record.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_between_the_fact_and_the_record_leaves_the_cut_run_to_its_end()
-> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start("sleep 30").await?;
  let guard = ProcessGroupGuard::new();
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let run = reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?;
  let gate = hold_cut_end_after_finish(&stack, run).await?;
  replay_before_the_record_write(&stack, &worker.id, "run-cut").await?;
  assert!(child_reports(&stack, &manager.id)?.is_empty());
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  gate.released.notify_one();
  track_continuation(&stack, &worker.id, &guard).await?;
  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, "run-cut"))).await?;
  assert_continued_and_unreported(&stack, &manager.id, &worker.id)
}

/// The replay starts before the drain's finish and reads its facts after the continuation exists. The continuation
/// declared a blocker, so it has finished and reports only at its end: no later run holds the cut run's report back.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_across_the_finish_and_the_continuation_reports_nothing() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("resumed")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;
  let continued = TaskExecutionAdapter::outside_stop_continuation_id(&worker.id, "run-cut");
  let start = stack.adapter.hold_run_end_for_test(&continued, RunEndPoint::BeforeFinish);
  let end = stack.adapter.hold_run_end_for_test(&continued, RunEndPoint::AfterFinish);
  replay_across_the_finish(&stack, &worker.id, "run-cut", async || {
    tokio::time::timeout(Duration::from_secs(30), start.reached.notified()).await?;
    std::fs::write(
      stack
        .store()
        .run_dir(&worker.id, &continued)
        .join(charliebot_store::run_conclusion::REPORT_FILE_NAME),
      "BLOCKED: approve the login\n",
    )?;
    start.released.notify_one();
    tokio::time::timeout(Duration::from_secs(30), end.reached.notified()).await?;
    settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, "run-cut"))).await
  })
  .await?;
  assert_continued_and_unreported(&stack, &manager.id, &worker.id)?;
  end.released.notify_one();
  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, &continued))).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "only the continuation reports: {reports:?}");
  assert_eq!(reports[0]["outcome"], "blocked", "{reports:?}");
  Ok(())
}

/// The replay reads a cut continuation's terminal fact before the drain wrote the record.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_between_the_fact_and_the_record_of_a_cut_continuation_names_the_reboot()
-> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let run = cut_continuation_record(&worker.id, "run-cut", RunKind::Work)?;
  let run_id = run.id.clone();
  let gate = hold_cut_end_after_finish(&stack, run).await?;
  replay_before_the_record_write(&stack, &worker.id, &run_id).await?;
  assert!(child_reports(&stack, &manager.id)?.is_empty());
  gate.released.notify_one();
  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, &run_id))).await?;
  assert_one_reboot_report(&stack, &manager.id)
}

/// The replay starts before a cut continuation's finish and reads its facts before the drain reports.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_across_the_finish_of_a_cut_continuation_names_the_reboot() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let run = cut_continuation_record(&worker.id, "run-cut", RunKind::Work)?;
  let run_id = run.id.clone();
  launch_reboot_cut_run(&stack, run).await?;
  let end = stack.adapter.hold_run_end_for_test(&run_id, RunEndPoint::AfterFinish);
  replay_across_the_finish(&stack, &worker.id, &run_id, async || {
    tokio::time::timeout(Duration::from_secs(30), end.reached.notified()).await?;
    Ok(())
  })
  .await?;
  assert!(child_reports(&stack, &manager.id)?.is_empty(), "the replay leaves the open end alone");
  end.released.notify_one();
  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, &run_id))).await?;
  assert_one_reboot_report(&stack, &manager.id)
}

/// A run launched after the boot whose process ended unseen keeps today's behavior: it fails with
/// `UNWATCHED_END` and nothing continues it.
#[tokio::test]
#[ignore = "integration"]
async fn an_unseen_end_after_the_boot_is_not_continued() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-unseen", RunKind::Work).await?;
  stack.launch(&worker.id, "run-unseen", DEAD_PID, DEAD_PID_START).await?;
  let run_dir = stack.store().run_dir(&worker.id, "run-unseen");
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(
    run_dir.join(RAW_LOG_NAME),
    "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
  )?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-unseen").await?, RunOutcomeKind::Failed);
  let run = stack.store().read_run_sync(&worker.id, "run-unseen")?.expect("the run is recorded");
  assert!(run.error.expect("the unseen end records an error").starts_with(UNWATCHED_END));

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .all(|run| run.retry_of_run_id.is_none()),
    )
  })
  .await?;
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A run with no launch time whose process ended unseen is not a reboot's: it fails with
/// `UNWATCHED_END` and nothing continues it.
#[tokio::test]
#[ignore = "integration"]
async fn an_unseen_end_without_a_launch_time_is_not_continued() -> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  let record = RunRecord {
    pid: Some(DEAD_PID),
    pid_start: Some(DEAD_PID_START.to_string()),
    ..queued_work(&worker.id, "run-no-start")
  };
  stack.register(record).await?;
  let run_dir = stack.store().run_dir(&worker.id, "run-no-start");
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(
    run_dir.join(RAW_LOG_NAME),
    "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\n",
  )?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-no-start").await?, RunOutcomeKind::Failed);

  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .all(|run| run.retry_of_run_id.is_none()),
    )
  })
  .await?;
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 1);
  Ok(())
}

/// A continuation that a second reboot cuts is not continued again: it ends failed, and the
/// parent's report names the reboot.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_reboot_cut_of_a_continuation_ends_failed_naming_the_reboot() -> anyhow::Result<()>
{
  pin_reboot_boot();
  let stack = Stack::start("sleep 30").await?;
  let guard = ProcessGroupGuard::new();
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  launch_reboot_cut_run(&stack, reboot_cut_record(&worker.id, "run-cut", RunKind::Work)?).await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-cut").await?, RunOutcomeKind::Failed);
  settle_until(|| {
    Ok(
      stack
        .store()
        .list_run_records_sync(&worker.id)?
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some("run-cut")),
    )
  })
  .await?;
  let continued = continuation_of_run(&stack, &worker.id, "run-cut")?;
  settle_until(|| {
    Ok(stack.store().read_run_sync(&worker.id, &continued.id)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let pid = stack
    .store()
    .read_run_sync(&worker.id, &continued.id)?
    .and_then(|run| run.pid)
    .expect("the continuation records its pid");
  guard.track(pid);

  // While the continuation runs, the task stays open and the parent hears no failure.
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(child_reports(&stack, &manager.id)?.is_empty());
  assert_eq!(stack.store().list_run_records_sync(&worker.id)?.len(), 2);

  // The second reboot: the continuation's launch predates the pinned boot, so the next drain
  // reads its end as the reboot's.
  backdate_started_at(&stack, &worker.id, &continued.id)?;
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, &continued.id).await?, RunOutcomeKind::Failed);

  settle_until(|| Ok(!child_reports(&stack, &manager.id)?.is_empty())).await?;
  assert_eq!(
    stack.store().list_run_records_sync(&worker.id)?.len(),
    2,
    "a continuation is never continued again"
  );
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(summary.contains("reboot"), "{summary}");
  Ok(())
}

/// The record of the continuation of a reboot-cut run `stopped`, which a second reboot cut too.
fn cut_continuation_record(
  session_id: &str,
  stopped: &str,
  kind: RunKind,
) -> anyhow::Result<RunRecord> {
  let id = TaskExecutionAdapter::outside_stop_continuation_id(session_id, stopped);
  Ok(RunRecord {
    retry_of_run_id: Some(stopped.to_string()),
    ..reboot_cut_record(session_id, &id, kind)?
  })
}

/// Drain the cut continuation `run` and hold its end between the finish and the report.
async fn hold_cut_end_after_finish(
  stack: &Stack,
  run: RunRecord,
) -> anyhow::Result<Arc<RunEndGate>> {
  let (session_id, run_id) = (run.session_id.clone(), run.id.clone());
  launch_reboot_cut_run(stack, run).await?;
  let gate = stack.adapter.hold_run_end_for_test(&run_id, RunEndPoint::AfterFinish);
  stack.node_pass(&session_id).await?;
  tokio::time::timeout(Duration::from_secs(30), gate.reached.notified()).await?;
  Ok(gate)
}

/// The parent holds one report, a failure whose summary names the reboot.
fn assert_one_reboot_report(stack: &Stack, manager_id: &str) -> anyhow::Result<()> {
  let reports = child_reports(stack, manager_id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  let summary = reports[0]["summary"].as_str().unwrap_or_default();
  assert!(summary.contains("reboot"), "{summary}");
  Ok(())
}

/// Replay the node while the drain holds the cut continuation's end: the replay leaves the run to that
/// end, and the parent then holds one report, which names the reboot.
async fn replay_inside_the_held_end(
  stack: &Stack,
  manager_id: &str,
  run: RunRecord,
) -> anyhow::Result<()> {
  let (session_id, run_id) = (run.session_id.clone(), run.id.clone());
  let gate = hold_cut_end_after_finish(stack, run).await?;
  stack.node_pass(&session_id).await?;
  assert!(child_reports(stack, manager_id)?.is_empty(), "the replay leaves the open end alone");
  gate.released.notify_one();
  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&session_id, &run_id))).await?;
  assert_one_reboot_report(stack, manager_id)
}

/// A replay that runs before the drain's end reports a cut continuation names the reboot.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_before_the_drain_reports_a_cut_continuation_names_the_reboot()
-> anyhow::Result<()> {
  pin_reboot_boot();
  let stack = Stack::start(&result_script("never")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let run = cut_continuation_record(&worker.id, "run-cut", RunKind::Work)?;
  replay_inside_the_held_end(&stack, &manager.id, run).await
}

/// The same replay of a cut review continuation names the reboot and starts no further review.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_before_the_drain_reports_a_cut_review_continuation_names_the_reboot()
-> anyhow::Result<()> {
  pin_reboot_boot();
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start(&result_script("never")).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  // The head's first review, which the first reboot cut, and its continuation.
  let first_id = control_events::stable_run_id(&worker.id, "review:run-work:1");
  let reviews_the_head = |record: RunRecord| RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.clone()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    work_commits: Some(1),
    ..record
  };
  let first = RunRecord {
    started_at: Some(UtcDateTime::parse("2019-05-01T00:00:00Z")?),
    ..queued_run(&worker.id, &first_id, RunKind::Review)
  };
  stack.register(reviews_the_head(first)).await?;
  let mut cut = RunOutcome::new(RunOutcomeKind::Failed);
  cut.exit_code = Some(-1);
  cut.error = Some(UNWATCHED_END.to_string());
  stack.store().record_finish(&worker.id, &first_id, cut).await?;
  let continued =
    reviews_the_head(cut_continuation_record(&worker.id, &first_id, RunKind::Review)?);
  replay_inside_the_held_end(&stack, &manager.id, continued).await?;
  assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Review)?.len(), 2);
  Ok(())
}

/// A server that restarts after a cut continuation's finish and before its report sends the report
/// from the next boot's replay, which names the reboot.
#[test]
#[ignore = "integration"]
fn a_restart_before_a_cut_continuation_is_reported_names_the_reboot() -> anyhow::Result<()> {
  pin_reboot_boot();
  let runtime = followed_server_runtime()?;
  let (stack, manager_id) = runtime.block_on(async {
    let stack = Stack::start(&result_script("never")).await?;
    let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
    let worker =
      stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
    let run = cut_continuation_record(&worker.id, "run-cut", RunKind::Work)?;
    let run_id = run.id.clone();
    launch_reboot_cut_run(&stack, run).await?;
    // The finish is on record and no end is open: no node pass ran, so nothing has reported.
    let mut cut = RunOutcome::new(RunOutcomeKind::Failed);
    cut.exit_code = Some(-1);
    cut.error = Some(UNWATCHED_END.to_string());
    stack.store().record_finish(&worker.id, &run_id, cut).await?;
    assert!(child_reports(&stack, &manager.id)?.is_empty());
    anyhow::Ok((stack, manager.id))
  })?;
  restart_server(runtime, &stack)?;

  let runtime = followed_server_runtime()?;
  let (next, _) = boot_again(&runtime, &stack)?;
  assert_one_reboot_report(&next, &manager_id)
}

/// A drained worker run whose end fails out of space is handed to the end-landing retry. The pass does not wait for the
/// drain's follow, so the follow's failure reaches the retry, which completes the run's follow-up.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_worker_run_out_of_space_at_its_end_is_handed_to_the_retry() -> anyhow::Result<()>
{
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-drained", RunKind::Work).await?;
  stack.launch(&worker.id, "run-drained", 424_901, "1-424000").await?;
  stage_raw_result(&stack.store().run_dir(&worker.id, "run-drained"), Duration::from_secs(3600))?;
  stack.fail_follow_up(1, &enospc_text());

  stack.node_pass(&worker.id).await?;

  settle_until(|| Ok(stack.store().task_state(&worker.id)? == "completed")).await?;
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&worker.id)?, "run-drained")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// A worker run that re-attaches after a restart and ends its turn without its declared output is handed the missing
/// line in that turn. The continuation writes the file, and the task closes completed with one report.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_worker_run_is_handed_its_missing_output_in_the_same_turn()
-> anyhow::Result<()> {
  const RUN_ID: &str = "run-reattached";
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "the report is in my reply"});
  let continuation = format!(
    "mkdir -p '{}' && printf 'report\\n' > '{}'\n{}",
    output.parent().context("an output has a parent")?.display(),
    output.display(),
    events_script(&[init.clone(), result.clone()], 0)
  );
  let option = script_option(BACKEND_ID, &continuation);
  let stack =
    Stack::start_on_home(Arc::clone(&home), vec![option], vec![BACKEND_ID.to_string()]).await?;
  let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
  std::fs::write(list, json!(["expected-outputs"]).to_string())?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&worker.id, RUN_ID, RunKind::Work)
  };
  stack
    .register_with_task_spec(record, &format!("## Expected Outputs\n- {}\n", output.display()))
    .await?;
  stack.launch(&worker.id, RUN_ID, DEAD_PID, DEAD_PID_START).await?;
  // The process ended before the restart, having named its conversation and ended its turn without the file.
  let run_dir = stack.store().run_dir(&worker.id, RUN_ID);
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(run_dir.join(RAW_LOG_NAME), format!("{init}\n{result}\n"))?;

  stack.node_pass(&worker.id).await?;
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;

  assert!(output.is_file(), "the continuation wrote the declared output");
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

// ---------------------------------------------------------------------------
// A re-attached worker run whose process a relaunch replaces
// ---------------------------------------------------------------------------

/// The run a relaunch replaces. Its first process is a live `sleep` that the test ends; the relaunch is the continuation
/// the turn-end check starts once that process ends without the declared output.
const RELAUNCH_RUN: &str = "run-relaunched";

/// The turn the first process ends: its conversation is named and its turn has a success result.
fn ended_turn_log() -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "the report is in my reply"});
  format!("{init}\n{result}\n")
}

/// Writes the turn `ended_turn_log` names to the run's raw log, as a process that ended before the restart left it.
fn write_raw_log(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  let run_dir = stack.store().run_dir(session_id, run_id);
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(run_dir.join(RAW_LOG_NAME), ended_turn_log())?;
  Ok(())
}

/// The relaunched process: it writes its pid to `started`, waits for `release`, then runs `tail`.
fn relaunch_script(started: &Path, release: &Path, tail: &str) -> String {
  format!(
    "printf '%s' $$ > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n{tail}",
    started.display(),
    release.display()
  )
}

/// The relaunched turn that writes the declared output and ends with a success result.
fn relaunch_success_tail(output: &Path) -> anyhow::Result<String> {
  let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
  let result = json!({"type": event_types::RESULT, "subtype": "success", "result": "the report is in my reply"});
  Ok(format!(
    "mkdir -p '{}' && printf 'report\\n' > '{}'\n{}",
    output.parent().context("an output has a parent")?.display(),
    output.display(),
    events_script(&[init, result], 0)
  ))
}

/// A worker run re-attached from its live first process. The first process ends without the declared output, so the
/// turn-end check relaunches the run. `started` names the relaunched pid and `release` lets its turn begin.
struct RelaunchedRun {
  stack: Stack,
  manager_id: String,
  worker_id: String,
  first_pid: u32,
  launched_started_at: Option<UtcDateTime>,
  started: PathBuf,
  release: PathBuf,
}

async fn relaunched_run(
  dir: &Path,
  home: Arc<TempDir>,
  output: &Path,
  tail: &str,
) -> anyhow::Result<RelaunchedRun> {
  const MANAGER_BACKEND_ID: &str = "manager-backend";
  let started = dir.join("started");
  let release = dir.join("release");
  let option = script_option(BACKEND_ID, &relaunch_script(&started, &release, tail));
  let manager_option =
    script_option(MANAGER_BACKEND_ID, &result_script("the manager noted the report"));
  let options = vec![option, manager_option];
  let stack =
    Stack::start_on_home(Arc::clone(&home), options, vec![BACKEND_ID.to_string()]).await?;
  let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
  std::fs::write(list, json!(["expected-outputs"]).to_string())?;
  let manager =
    stack.node_on("manager", None, TaskProfile::Manager, None, MANAGER_BACKEND_ID).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&worker.id, RELAUNCH_RUN, RunKind::Work)
  };
  stack
    .register_with_task_spec(record, &format!("## Expected Outputs\n- {}\n", output.display()))
    .await?;

  let mut first = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  let pid_start = identity::pin_process_identity(first.id())
    .pid_start
    .context("the first process has a stat line")?;
  let launched = stack.launch(&worker.id, RELAUNCH_RUN, first.id(), &pid_start).await?;
  let run_dir = stack.store().run_dir(&worker.id, RELAUNCH_RUN);
  std::fs::create_dir_all(&run_dir)?;
  std::fs::write(run_dir.join(RAW_LOG_NAME), ended_turn_log())?;

  stack.node_pass(&worker.id).await?;
  let key = (worker.id.clone(), RELAUNCH_RUN.to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;
  first.kill()?;
  first.wait()?;
  Ok(RelaunchedRun {
    stack,
    manager_id: manager.id,
    worker_id: worker.id,
    first_pid: first.id(),
    launched_started_at: launched.started_at,
    started,
    release,
  })
}

/// The pid the relaunched process wrote to `started`, once it has begun and the run record holds that pid.
async fn relaunched_pid(run: &RelaunchedRun) -> anyhow::Result<u32> {
  let started = &run.started;
  settle_until(|| Ok(std::fs::read_to_string(started).is_ok_and(|pid| pid.parse::<u32>().is_ok())))
    .await?;
  let replacement = std::fs::read_to_string(started)?.parse()?;
  settle_until(|| {
    let record = run.stack.store().read_run_sync(&run.worker_id, RELAUNCH_RUN)?;
    Ok(record.and_then(|record| record.pid) == Some(replacement))
  })
  .await?;
  Ok(replacement)
}

/// The running-descendant count of a root session's row in the task tree.
fn running_descendants(stack: &Stack, session_id: &str) -> anyhow::Result<usize> {
  let snapshot = stack.store().task_tree_snapshot()?;
  let rows = stack.store().task_tree_page(&snapshot, None, true, None, 100)?.rows;
  let row = rows
    .iter()
    .find(|row| row.session_id == session_id)
    .context("the session has a task-tree row")?;
  Ok(row.running_descendant_count)
}

/// The runtime of a server that a restart stops while it follows a relaunched process. It is single-threaded, so no
/// task is in a poll while `restart_server` drops it. A multi-threaded drop can stop the process watcher under a follow
/// that another worker thread still polls, and that follow then ends the replacement as a failed run.
fn followed_server_runtime() -> anyhow::Result<Runtime> {
  Ok(Builder::new_current_thread().enable_all().build()?)
}

/// Stop the server the way a restart does: the let-go step, then the runtime's drop.
fn restart_server(runtime: Runtime, stack: &Stack) -> anyhow::Result<()> {
  runtime.block_on(recovery::let_go_step(Arc::clone(&stack.adapter)))?;
  drop(runtime);
  Ok(())
}

/// Boot a new server on the stack's home, as the next start does.
fn boot_again(runtime: &Runtime, stack: &Stack) -> anyhow::Result<(Stack, PassCounters)> {
  runtime.block_on(async {
    let options = stack.cfg.backends.options.clone();
    let next =
      Stack::start_on_home(Arc::clone(&stack.home), options, vec![BACKEND_ID.to_string()]).await?;
    let counters = next.boot().await?;
    anyhow::Ok((next, counters))
  })
}

/// The replaced run's relaunch is recorded as its newest process, and a restart while it runs follows it: the task
/// tree counts it running, and the next boot neither relaunches the run nor ends it.
#[test]
#[ignore = "integration"]
fn a_relaunched_worker_run_records_its_replacement_and_a_restart_follows_it() -> anyhow::Result<()>
{
  let dir = tempfile::tempdir()?;
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let tail = relaunch_success_tail(&output)?;
  let runtime = followed_server_runtime()?;
  let run = runtime.block_on(relaunched_run(dir.path(), Arc::clone(&home), &output, &tail))?;
  let replacement = runtime.block_on(relaunched_pid(&run))?;
  let stack = &run.stack;
  let record =
    stack.store().read_run_sync(&run.worker_id, RELAUNCH_RUN)?.context("the run is recorded")?;
  assert_ne!(record.pid, Some(run.first_pid), "the relaunch replaces the first process's identity");
  assert_eq!(
    record.started_at, run.launched_started_at,
    "a relaunch keeps the run's first start time"
  );
  assert!(record.ended_at.is_none() && record.exit_code.is_none(), "{record:?}");
  assert_eq!(stack.store().task_tree_activity(&run.worker_id)?.work_state, "running");
  assert_eq!(running_descendants(stack, &run.manager_id)?, 1);

  restart_server(runtime, stack)?;
  let runtime = server_runtime()?;
  let (next, counters) = boot_again(&runtime, stack)?;
  assert_eq!(counters.resumed, 1, "the restart re-attaches the replacement: {counters:?}");
  let after =
    next.store().read_run_sync(&run.worker_id, RELAUNCH_RUN)?.context("the run is recorded")?;
  assert_eq!(
    after.pid,
    Some(replacement),
    "the restart follows the replacement, not a new process"
  );
  assert_eq!(
    std::fs::read_to_string(&run.started)?,
    replacement.to_string(),
    "the restart launches nothing again"
  );
  assert!(after.ended_at.is_none(), "{after:?}");
  assert!(!next.store().run_has_terminal_outcome(&run.worker_id, RELAUNCH_RUN)?);
  Ok(())
}

/// A relaunched run whose replacement ends normally finishes once: one `run_finished`, its end metadata, one completed
/// report to its parent, and no second finish or report on a later boot.
#[test]
#[ignore = "integration"]
fn a_relaunched_worker_run_finishes_once_and_reports_once() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let tail = relaunch_success_tail(&output)?;
  let runtime = followed_server_runtime()?;
  let run = runtime.block_on(relaunched_run(dir.path(), Arc::clone(&home), &output, &tail))?;
  runtime.block_on(relaunched_pid(&run))?;
  restart_server(runtime, &run.stack)?;

  let runtime = server_runtime()?;
  let (next, counters) = boot_again(&runtime, &run.stack)?;
  assert_eq!(counters.resumed, 1, "{counters:?}");
  std::fs::write(&run.release, "")?;
  runtime.block_on(settle_until(|| Ok(!next.child_reports(&run.manager_id)?.is_empty())))?;

  assert_eq!(run_finished_count(&next, &run.worker_id, RELAUNCH_RUN)?, 1, "one run_finished");
  let record =
    next.store().read_run_sync(&run.worker_id, RELAUNCH_RUN)?.context("the run is recorded")?;
  assert!(record.ended_at.is_some() && record.exit_code == Some(0), "{record:?}");
  let reports = next.child_reports(&run.manager_id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");

  let (later, _) = boot_again(&runtime, &next)?;
  assert_eq!(
    run_finished_count(&later, &run.worker_id, RELAUNCH_RUN)?,
    1,
    "a later boot finishes nothing again"
  );
  assert_eq!(later.child_reports(&run.manager_id)?.len(), 1, "a later boot reports nothing again");
  Ok(())
}

/// A relaunched run that errors while its replacement lives ends the replacement: the end handling reads the newest
/// persisted identity, not the first process the re-attach began with.
#[test]
#[ignore = "integration"]
fn an_error_after_a_relaunch_ends_the_replacement_process() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let home = Arc::new(tempfile::tempdir()?);
  let output = home.path().join("artifacts").join("report.md");
  let tail = format!("printf '%s\\n' '{}'\nwhile :; do sleep 0.05; done", result_429());
  let runtime = server_runtime()?;
  let run = runtime.block_on(relaunched_run(dir.path(), Arc::clone(&home), &output, &tail))?;
  let replacement = runtime.block_on(relaunched_pid(&run))?;
  std::fs::write(&run.release, "")?;
  let stack = &run.stack;
  runtime.block_on(settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&run.worker_id)?, RELAUNCH_RUN)?.is_some())
  }))?;

  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&run.worker_id)?, RELAUNCH_RUN)?,
    Some(RunOutcomeKind::Failed)
  );
  let record =
    stack.store().read_run_sync(&run.worker_id, RELAUNCH_RUN)?.context("the run is recorded")?;
  assert_eq!(record.pid, Some(replacement), "the errored run keeps the replacement's identity");
  let boot = identity::read_host_boot_time()?;
  assert!(
    !identity::is_run_alive(
      record.pid,
      record.pid_start.as_deref(),
      record.started_at.map(UtcDateTime::into_inner),
      boot
    ),
    "the replacement is not alive after its run ended on error"
  );
  Ok(())
}

/// The after-port pass does not wait for a relaunched worker turn to end. The drain of the dead
/// worker run returns once its relaunch has started, so the pass logs its done line and drains the
/// next node while that turn still runs. The turn ends when the test releases it, and its report
/// reaches the parent as any running worker's does.
#[tokio::test]
#[ignore = "integration"]
async fn the_after_port_pass_finishes_while_a_relaunched_turn_still_runs() -> anyhow::Result<()> {
  const NEXT_RUN: &str = "run-next";
  // The declared output lives here. The runner sets TMPDIR to tmpfs, which a declared output may not use.
  let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
  let output = dir.path().join("artifacts").join("report.md");
  let started = dir.path().join("started");
  let release = dir.path().join("release");
  let option = script_option(
    BACKEND_ID,
    &relaunch_script(&started, &release, &relaunch_success_tail(&output)?),
  );
  let stack = Stack::start_with(vec![option], vec![BACKEND_ID.to_string()]).await?;
  let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
  std::fs::write(list, json!(["expected-outputs"]).to_string())?;
  let log = LogCapture::default();
  let _subscriber = log.install();
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  let record = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&worker.id, RELAUNCH_RUN, RunKind::Work)
  };
  stack
    .register_with_task_spec(record, &format!("## Expected Outputs\n- {}\n", output.display()))
    .await?;
  stack.launch(&worker.id, RELAUNCH_RUN, DEAD_PID, DEAD_PID_START).await?;
  write_raw_log(&stack, &worker.id, RELAUNCH_RUN)?;
  // The next node has no task spec, so its ended turn finishes its run without a relaunch. It has no
  // parent to report to.
  let next = stack.node("next", None, TaskProfile::Worker, None).await?;
  let next_run = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(&next.id, NEXT_RUN, RunKind::Work)
  };
  stack.register(next_run).await?;
  stack.launch(&next.id, NEXT_RUN, DEAD_PID, DEAD_PID_START).await?;
  write_raw_log(&stack, &next.id, NEXT_RUN)?;

  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  stack.features.services.open_port();
  yield_until(|| Ok(log.text().matches("task_tree_recovery_done").count() >= 1)).await?;

  // The relaunched process writes `started` and then waits for `release`, which the test has not written yet. So it is
  // still running when the pass's done line appears.
  yield_until(|| Ok(started.is_file())).await?;
  anyhow::ensure!(!release.exists(), "the relaunched turn ended before the test released it");
  assert!(stack.adapter.resume_follows().contains(&(worker.id.clone(), RELAUNCH_RUN.to_string())));
  assert_eq!(
    log_lines_naming(&log, "task_recovery_drained", &next.id),
    1,
    "the next node was drained"
  );
  yield_until(|| Ok(stack.store().run_has_terminal_outcome(&next.id, NEXT_RUN)?)).await?;

  std::fs::write(&release, "")?;
  yield_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  let reports = stack.child_reports(&manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  assert!(output.is_file(), "the relaunched turn wrote the declared output");
  Ok(())
}

/// A relaunched worker run gets the environment a fresh run of its session gets: the session id,
/// the session's cgroup, and a run token that names the run.
#[test]
#[ignore = "integration"]
fn a_relaunched_worker_run_gets_its_sessions_run_environment() -> anyhow::Result<()> {
  // The declared output lives here, outside the tmpfs TMPDIR the runner sets (see the test above).
  let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
  let home = Arc::new(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?);
  let output = dir.path().join("artifacts").join("report.md");
  let env_file = dir.path().join("env");
  let env_line = r#"printf '%s\n%s\n%s\n' "$CHARLIEBOT_SESSION_ID" "$CHARLIEBOT_SESSION_CGROUP" "$CHARLIEBOT_RUN_TOKEN""#;
  let tail = format!("{env_line} > '{}'\n{}", env_file.display(), relaunch_success_tail(&output)?);
  let runtime = server_runtime()?;
  let run = runtime.block_on(relaunched_run(dir.path(), Arc::clone(&home), &output, &tail))?;
  runtime.block_on(relaunched_pid(&run))?;
  std::fs::write(&run.release, "")?;
  let stack = &run.stack;
  runtime.block_on(settle_until(|| Ok(!stack.child_reports(&run.manager_id)?.is_empty())))?;

  let env = std::fs::read_to_string(&env_file)?;
  let lines: Vec<&str> = env.lines().collect();
  anyhow::ensure!(lines.len() == 3, "the relaunched turn wrote {env:?}");
  assert_eq!(lines[0], run.worker_id, "the session id");
  let cgroup = charliebot_agents::foreground::session_cgroup_dir(
    &charliebot_core::cgroup::system_cgroup_base_dir(),
    &run.worker_id,
  );
  assert_eq!(
    lines[1],
    cgroup.to_str().context("the session cgroup is UTF-8")?,
    "the session cgroup"
  );
  let claims = charliebot_core::run_token::verify_run_token(lines[2], "synthetic-access-key")?;
  assert_eq!(claims.session_id, run.worker_id, "the run token names the session");
  assert_eq!(claims.run_id, RELAUNCH_RUN, "the run token names the run");
  Ok(())
}

// ---------------------------------------------------------------------------
// A run whose process ended on an API error ends through every entry
// ---------------------------------------------------------------------------

/// The API error text of a backend's 429 result: the failure report must carry it.
const RESULT_429: &str =
  "API Error: 429 litellm.RateLimitError: RateLimitError: OpenAIException - rate limit exceeded";
/// A process identity no live process holds, for a run whose process ended before the boot.
const DEAD_PID: u32 = 424_901;
const DEAD_PID_START: &str = "1-424000";

/// The entry that ends a worker run: its first launch, a re-attach follow, or a boot drain.
#[derive(Clone, Copy, Debug)]
enum RunEntry {
  Launch,
  Reattach,
  Drain,
}

impl RunEntry {
  fn name(self) -> &'static str {
    match self {
      RunEntry::Launch => "the first launch",
      RunEntry::Reattach => "a re-attach follow",
      RunEntry::Drain => "a boot drain",
    }
  }
}

/// A Claude Code `result` event that ends a run with a 429 rejection.
fn result_429() -> Value {
  json!({"type": event_types::RESULT, "is_error": true, "api_error_status": 429, "result": RESULT_429})
}

/// The pool a pool-chosen ending case runs its worker on.
const AUTO_POOL_ID: &str = "auto";

/// The node an ending case runs on: a script-run worker under a manager, pool-chosen or named.
async fn ending_worker(
  pool_chosen: bool,
  scripts: Vec<String>,
) -> anyhow::Result<(Stack, String, String)> {
  let scripts = Scripts::new(scripts);
  let options = ["fake", "fake2"]
    .map(|id| BackendOption {
      billing: Some(PoolBilling::Subscription),
      ..scripts.option(id, BACKEND_TYPE)
    })
    .to_vec();
  let route = vec!["fake".to_string(), "fake2".to_string()];
  let stack = if pool_chosen {
    let auto = PoolConfig {
      id: AUTO_POOL_ID.to_string(),
      label: "Auto".to_string(),
      members: ["fake", "fake2"]
        .map(|backend| PoolMember { backend: backend.to_string() })
        .to_vec(),
      visible: true,
    };
    Stack::start_with_auto(options, route, auto).await?
  } else {
    Stack::start_with(options, route).await?
  };
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  if pool_chosen {
    stack.store().switch_backend(&worker.id, AUTO_POOL_ID).await?;
    let guard = stack.store().control_lock().await;
    let member = Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!("fake"))]);
    stack
      .store()
      .update_task_slot_fields_locked(&guard, &worker.id, model_pool::OWNER, member)
      .await?;
  }
  Ok((stack, manager.id, worker.id))
}

/// A queued work run on `node_id` that runs on the `fake` backend.
async fn ending_run(
  stack: &Stack,
  node_id: &str,
  run_id: &str,
  input_ids: Vec<String>,
) -> anyhow::Result<RunRecord> {
  let record = RunRecord { input_event_ids: input_ids, ..backed_work_run(node_id, run_id) };
  stack.register_with_task_spec(record, "synthetic script run").await
}

/// A work run on the synthetic backend, which launches and ends on its script.
fn backed_work_run(node_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    ..synthetic_run(node_id, run_id, RunKind::Work)
  }
}

/// Stage a raw log that ends in the 429 result, with the cursor at the start of that line, as a run whose process died
/// unseen leaves it. Returns the raw log's write time.
fn stage_raw_429(run_dir: &Path, age: Duration) -> anyhow::Result<SystemTime> {
  stage_raw_error(run_dir, &result_429(), age)
}

/// Stage a raw log whose one line is a successful result that carries `verdict`, as a review whose process died after its
/// closing words leaves it.
fn stage_raw_verdict(run_dir: &Path, verdict: &str) -> anyhow::Result<()> {
  std::fs::create_dir_all(run_dir)?;
  let line = json!({"type": event_types::RESULT, "subtype": "success", "result": verdict});
  std::fs::write(run_dir.join(RAW_LOG_NAME), format!("{line}\n"))?;
  Ok(())
}

/// Run one ending case through `entry`. Returns the stack with the manager and worker ids, the run id, and the raw
/// log's staged write time for an entry that ends in the boot.
async fn run_ending_entry(
  entry: RunEntry,
  pool_chosen: bool,
) -> anyhow::Result<(Stack, String, String, String, Option<SystemTime>)> {
  let run_id = "run-ending";
  let follow_up =
    if pool_chosen { result_script("retry finished") } else { result_script("manager noted") };
  let scripts = match entry {
    RunEntry::Launch => vec![events_script(&[result_429()], 1), follow_up],
    RunEntry::Reattach | RunEntry::Drain => vec![follow_up],
  };
  let (stack, manager_id, worker_id) = ending_worker(pool_chosen, scripts).await?;
  let staged = match entry {
    RunEntry::Launch => {
      let admitted = stack
        .dispatch
        .admit_input(&worker_id, event_types::USER, "run the script", "user", json!({}))
        .await?;
      let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
      ending_run(&stack, &worker_id, run_id, vec![input_id]).await?;
      stack.adapter.launch(&worker_id, run_id)?;
      stack.wait_terminal(&worker_id, run_id).await?;
      None
    }
    RunEntry::Reattach => {
      let guard = ProcessGroupGuard::new();
      let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 120"])
        .env(CHARLIEBOT_HOME_ENV, stack.home.path())
        .process_group(0)
        .spawn()?;
      let pid = child.id();
      guard.track(pid);
      let pin = identity::pin_process_identity(pid);
      ending_run(&stack, &worker_id, run_id, Vec::new()).await?;
      stack
        .launch(
          &worker_id,
          run_id,
          pid,
          pin.pid_start.as_deref().context("the live process has an identity")?,
        )
        .await?;
      stage_raw_429(&stack.store().run_dir(&worker_id, run_id), Duration::from_secs(30))?;
      stack.adapter.resume_run(&worker_id, run_id, None, ReattachHold::none()).await?;
      wait_for_child(&mut child)?;
      // A live run ends now, not at its raw log's last write.
      None
    }
    RunEntry::Drain => {
      ending_run(&stack, &worker_id, run_id, Vec::new()).await?;
      stack.launch(&worker_id, run_id, DEAD_PID, DEAD_PID_START).await?;
      let staged =
        stage_raw_429(&stack.store().run_dir(&worker_id, run_id), Duration::from_secs(3600))?;
      stack.node_pass(&worker_id).await?;
      // The drain's follow lands the end after the pass returns.
      stack.wait_terminal(&worker_id, run_id).await?;
      Some(staged)
    }
  };
  Ok((stack, manager_id, worker_id, run_id.to_string(), staged))
}

/// Wait for the re-attached process to end, and fail when the end handling leaves it running.
fn wait_for_child(child: &mut Child) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    if child.try_wait()?.is_some() {
      return Ok(());
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "the end handling left the re-attached process running"
    );
    std::thread::sleep(Duration::from_millis(20));
  }
}

/// One ending run's result: one failed end record, and the first launch's follow-up on both node kinds.
async fn assert_ending(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
  run_id: &str,
  pool_chosen: bool,
) -> anyhow::Result<()> {
  let facts = stack.run_events(worker_id)?;
  let events = stack.run_event_values(worker_id)?;
  let ends = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::RUN_FINISHED && event["run_id"].as_str() == Some(run_id)
    })
    .count();
  assert_eq!(ends, 1, "exactly one end record: {events:?}");
  assert_eq!(run_records::terminal_outcome(&facts, run_id)?, Some(RunOutcomeKind::Failed));
  let run = stack.store().read_run_sync(worker_id, run_id)?.context("the run is recorded")?;
  assert_eq!(run.exit_code, Some(-1), "{run:?}");
  if pool_chosen {
    let switches =
      events.iter().filter(|event| event["type"] == event_types::QUOTA_FAILOVER).count();
    assert_eq!(switches, 1, "the pool-chosen run fails over: {events:?}");
    settle_until(|| {
      Ok(
        stack
          .run_records(worker_id)?
          .iter()
          .any(|candidate| candidate.retry_of_run_id.as_deref() == Some(run_id)),
      )
    })
    .await?;
    let retry = stack
      .run_records(worker_id)?
      .into_iter()
      .find(|candidate| candidate.retry_of_run_id.as_deref() == Some(run_id))
      .expect("the failover registers its retry");
    assert_eq!(retry.backend.as_deref(), Some("fake2"), "the retry runs on the next pool member");
    stack.wait_terminal(worker_id, &retry.id).await?;
  } else {
    settle_until(|| Ok(!stack.child_reports(manager_id)?.is_empty())).await?;
    let reports = stack.child_reports(manager_id)?;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0]["outcome"], "failed");
    let summary = reports[0]["summary"].as_str().unwrap_or_default();
    assert!(
      summary.contains("429") && summary.contains("rate limit exceeded"),
      "the report carries the API error: {summary:?}"
    );
  }
  Ok(())
}

/// The 429 result lines an ended run wrote to its events log.
fn result_lines(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<usize> {
  let path = stack.store().run_dir(session_id, run_id).join(RUN_EVENTS_NAME);
  Ok(
    std::fs::read_to_string(path)?
      .lines()
      .filter(|line| {
        serde_json::from_str::<Value>(line)
          .is_ok_and(|event| event["type"] == event_types::RESULT && event["result"] == RESULT_429)
      })
      .count(),
  )
}

/// Leave the crash window's pending close report on a node: a close fact naming `manager_id`, then the reopen that
/// lets the same boot drain the node's run.
async fn seed_pending_report(
  stack: &Stack,
  session_id: &str,
  manager_id: &str,
) -> anyhow::Result<()> {
  let close = control_events::build_control_event(
    event_types::TASK_CLOSED,
    "system",
    session_id,
    Some(&control_events::stable_close_event_id(session_id, "pending-report")),
    None,
    [
      ("request_id".to_string(), json!("pending-report")),
      ("outcome".to_string(), json!("cancelled")),
      ("summary".to_string(), json!("a report the crash window owed")),
      ("result_refs".to_string(), json!([])),
      ("run_ids".to_string(), json!([])),
      ("report_to".to_string(), json!(manager_id)),
    ],
  );
  {
    let guard = stack.store().control_lock().await;
    stack.store().append_control_fact(&guard, session_id, close).await?;
  }
  stack
    .completion
    .restore_task(
      session_id,
      "reopen-pending-report",
      "the restart reopens the node",
      &CallerIdentity::Operator,
    )
    .await?;
  Ok(())
}

/// A 429 result ends a worker run the same way through the first launch, a re-attach follow and a boot drain. Each
/// entry has one failed end record, and the pool-chosen node fails over to a new work run.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_run_ends_the_same_way_through_every_entry_on_a_pool_node() -> anyhow::Result<()> {
  for entry in [RunEntry::Launch, RunEntry::Reattach, RunEntry::Drain] {
    let (stack, manager_id, worker_id, run_id, staged) = run_ending_entry(entry, true).await?;
    assert_ending(&stack, &manager_id, &worker_id, &run_id, true)
      .await
      .with_context(|| format!("the pool-chosen node through {}", entry.name()))?;
    if let Some(staged) = staged {
      let run = stack.store().read_run_sync(&worker_id, &run_id)?.expect("the run is recorded");
      let ended_at = run.ended_at.expect("the drain lands an end time").into_inner();
      assert!(
        (ended_at - OffsetDateTime::from(staged)).abs() < time::Duration::seconds(1),
        "the drained run's end time is the raw log's last write"
      );
    }
    assert_eq!(result_lines(&stack, &worker_id, &run_id)?, 1, "the result line is written once");
  }
  Ok(())
}

/// A named-backend node ends the same way through every entry: one failed end record and one parent report carrying
/// the API error text.
#[tokio::test]
#[ignore = "integration"]
async fn a_worker_run_ends_the_same_way_through_every_entry_on_a_named_node() -> anyhow::Result<()>
{
  for entry in [RunEntry::Launch, RunEntry::Reattach, RunEntry::Drain] {
    let (stack, manager_id, worker_id, run_id, _staged) = run_ending_entry(entry, false).await?;
    assert_ending(&stack, &manager_id, &worker_id, &run_id, false)
      .await
      .with_context(|| format!("the named node through {}", entry.name()))?;
    assert_eq!(result_lines(&stack, &worker_id, &run_id)?, 1, "the result line is written once");
  }
  Ok(())
}

/// The drain checkpoints the line it ended on, so a second node recovery appends no copy and starts no second drain.
#[tokio::test]
#[ignore = "integration"]
async fn a_second_node_recovery_keeps_one_result_line() -> anyhow::Result<()> {
  let (stack, _manager_id, worker_id, run_id, _staged) =
    run_ending_entry(RunEntry::Drain, false).await?;
  assert_eq!(result_lines(&stack, &worker_id, &run_id)?, 1);
  let run_dir = stack.store().run_dir(&worker_id, &run_id);
  let raw_len = std::fs::metadata(run_dir.join(RAW_LOG_NAME))?.len();
  assert_eq!(
    charliebot_agents::transport::cursor::read_raw_cursor(&run_dir.join(CURSOR_NAME)),
    raw_len,
    "the drained run's cursor reaches the raw log's end"
  );

  let log = LogCapture::default();
  {
    let _capture = log.install();
    stack.node_pass(&worker_id).await?;
  }
  assert_eq!(
    result_lines(&stack, &worker_id, &run_id)?,
    1,
    "the second pass appends no result line"
  );
  assert!(
    !log.text().contains("task_recovery_drain"),
    "the second pass drains nothing: {}",
    log.text()
  );
  Ok(())
}

/// The drain's end handling leaves the node's pending input and pending report for the same recovery pass, and the
/// run's ending no longer aborts the node. The node is pool-chosen: a named node's failed run would archive it, and an
/// archived task keeps its pending input as history.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_run_dispatches_its_pending_input_and_report() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(true, vec![result_script("noted"); 4]).await?;
  let run_id = "run-drained";
  ending_run(&stack, &worker_id, run_id, Vec::new()).await?;
  stack.launch(&worker_id, run_id, DEAD_PID, DEAD_PID_START).await?;
  stage_raw_429(&stack.store().run_dir(&worker_id, run_id), Duration::from_secs(3600))?;
  // The close and reopen of the crash window come first: an input admitted before them is no longer pending.
  seed_pending_report(&stack, &worker_id, &manager_id).await?;
  let admitted = stack
    .dispatch
    .admit_input(&worker_id, event_types::USER, "follow up after the restart", "user", json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();

  let log = LogCapture::default();
  {
    let _capture = log.install();
    let pass = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
    assert_eq!(pass.drained, 1);
  }
  assert!(!log.text().contains("task_recovery_node_failed"), "{}", log.text());
  settle_until(|| Ok(stack.dispatch.pending_inputs(&worker_id)?.is_empty())).await?;
  let claimed = stack
    .run_records(&worker_id)?
    .into_iter()
    .filter(|candidate| candidate.input_event_ids.contains(&input_id))
    .count();
  assert_eq!(claimed, 1, "a run claims the pending input: {:?}", stack.run_records(&worker_id)?);
  let report = stack
    .child_reports(&manager_id)?
    .into_iter()
    .find(|report| report["outcome"] == "cancelled")
    .context("the pending report reaches the manager")?;
  assert_eq!(report["child_session_id"], worker_id.as_str());
  assert_eq!(report["summary"], "a report the crash window owed");
  Ok(())
}

/// A live message admitted after the walk and before the launches run joins the node's queued input
/// without a second
/// launch. The walk leaves the queued input for the launches, and the launches wait for the port,
/// so the message lands
/// in between. Each input is claimed by exactly one run.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_message_before_the_launches_runs_each_input_once() -> anyhow::Result<()> {
  let (stack, _manager_id, worker_id) =
    ending_worker(false, vec![result_script("noted"); 4]).await?;
  let log = LogCapture::default();
  let _capture = log.install();
  // The input is queued before the boot: with no executor, admitting it launches nothing.
  stack.dispatch.set_executor(None);
  let queued = stack
    .dispatch
    .admit_input(&worker_id, event_types::USER, "queued before the boot", "user", json!({}))
    .await?;
  let queued_id = queued["id"].as_str().context("the queued input has an id")?.to_string();
  stack.dispatch.set_executor(Some(stack.adapter.clone()));

  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  anyhow::ensure!(
    stack.dispatch.pending_inputs(&worker_id)?.len() == 1,
    "the walk leaves the queued input for the launches"
  );
  // The launches wait for the port, so a live message admitted now reaches the node before they
  // run.
  let live = stack
    .dispatch
    .admit_input(&worker_id, event_types::USER, "a live message", "user", json!({}))
    .await?;
  let live_id = live["id"].as_str().context("the live input has an id")?.to_string();

  open_port_and_wait_for_done_lines(&stack, &log, 1).await?;
  settle_until(|| Ok(stack.dispatch.pending_inputs(&worker_id)?.is_empty())).await?;
  for input_id in [&queued_id, &live_id] {
    let claims = stack
      .run_records(&worker_id)?
      .iter()
      .filter(|run| run.input_event_ids.contains(input_id))
      .count();
    assert_eq!(
      claims,
      1,
      "input {input_id} is claimed by one run: {:?}",
      stack.run_records(&worker_id)?
    );
  }
  Ok(())
}

/// A manager resume whose follow returns an error lands the first launch's failure: a failed end record and the
/// "Turn failed" notice in the manager's own session.
#[tokio::test]
#[ignore = "integration"]
async fn a_manager_resume_error_lands_the_turn_failure() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  stack.queue_run(&manager.id, "run-turn", RunKind::ManagerTurn).await?;
  stack.launch(&manager.id, "run-turn", DEAD_PID, DEAD_PID_START).await?;
  let run_dir = stack.store().run_dir(&manager.id, "run-turn");
  std::fs::create_dir_all(&run_dir)?;
  // The resume fails before its follow: a capture context that does not parse.
  std::fs::write(run_dir.join("final_stdout.context.json"), b"not a capture context")?;

  stack.node_pass(&manager.id).await?;

  // The landing writes the end record and then the notice; waiting on the notice waits for both.
  settle_until(|| {
    let events = stack.run_event_values(&manager.id)?;
    Ok(events.iter().any(|event| {
      event["type"] == event_types::ERROR
        && event["content"].as_str().is_some_and(|text| text.starts_with("Turn failed"))
    }))
  })
  .await?;
  let events = stack.run_event_values(&manager.id)?;
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&manager.id)?, "run-turn")?,
    Some(RunOutcomeKind::Failed)
  );
  let run =
    stack.store().read_run_sync(&manager.id, "run-turn")?.context("the turn is recorded")?;
  assert_eq!(run.exit_code, Some(-1), "{run:?}");
  let notice = events.iter().any(|event| {
    event["type"] == event_types::ERROR
      && event["content"].as_str().is_some_and(|text| text.starts_with("Turn failed"))
  });
  assert!(notice, "the manager session shows the turn failure: {events:?}");
  Ok(())
}

/// A backend id that `backends.options` no longer names, as a config edit leaves a run's recorded backend.
const RETIRED_BACKEND_ID: &str = "retired-backend";
/// The text a resume of a run on that backend is refused with: the backend resolution's own error.
const ABSENT_BACKEND_REFUSAL: &str =
  "resolved backend 'retired-backend' is not in backends.options";

/// A queued run of `kind` on `node_id` whose recorded backend the config no longer names.
async fn refused_run(
  stack: &Stack,
  node_id: &str,
  run_id: &str,
  kind: RunKind,
) -> anyhow::Result<RunRecord> {
  let record = RunRecord {
    backend: Some(RETIRED_BACKEND_ID.to_string()),
    model: Some(format!("{RETIRED_BACKEND_ID}-model")),
    ..synthetic_run(node_id, run_id, kind)
  };
  stack.register_with_task_spec(record, "synthetic script run").await
}

/// The refused run lands failed with the refusal text, its parent hears the failure in a child report carrying that
/// text, and its worker task archives.
async fn assert_refused_run_closed(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
  run_id: &str,
) -> anyhow::Result<()> {
  assert_eq!(stack.wait_terminal(worker_id, run_id).await?, RunOutcomeKind::Failed);
  let run =
    stack.store().read_run_sync(worker_id, run_id)?.context("the refused run is recorded")?;
  let error = run.error.as_deref().context("the refused run records its refusal")?;
  assert!(error.contains(ABSENT_BACKEND_REFUSAL), "{error}");
  settle_until(|| {
    Ok(stack.child_reports(manager_id)?.iter().any(|report| report["outcome"] == "failed"))
  })
  .await?;
  let report = stack
    .child_reports(manager_id)?
    .into_iter()
    .find(|report| report["outcome"] == "failed")
    .context("the parent hears the refused run")?;
  assert_eq!(report["child_session_id"], worker_id);
  assert_eq!(report["result_refs"], json!([format!("run:{run_id}")]));
  let summary = report["summary"].as_str().context("the child report carries a summary")?;
  assert!(summary.contains(ABSENT_BACKEND_REFUSAL), "{report}");
  // The server archives the worker after its report lands, so the archive is awaited, not read right after the report.
  settle_until(|| Ok(stack.store().task_state(worker_id)? == "archived")).await?;
  Ok(())
}

/// A run whose process ended before the boot, and whose backend `backends.options` no longer names, closes failed at
/// that boot. Its parent gets the refusal in a child report. The drain path resumes such a run.
#[tokio::test]
#[ignore = "integration"]
async fn a_dead_run_whose_backend_is_absent_at_start_closes_failed_and_reports_to_its_parent()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  let run_id = "run-refused";
  refused_run(&stack, &worker_id, run_id, RunKind::Work).await?;
  stack.launch(&worker_id, run_id, DEAD_PID, DEAD_PID_START).await?;

  let log = LogCapture::default();
  {
    let _capture = log.install();
    stack.boot().await?;
  }
  assert!(!log.text().contains("task_recovery_node_failed"), "{}", log.text());
  assert_refused_run_closed(&stack, &manager_id, &worker_id, run_id).await
}

/// A manager turn whose backend `backends.options` no longer names closes failed at the boot that finds it. A manager
/// turn's failed end reports to no parent by itself, so the refusal reaches the child report here.
#[tokio::test]
#[ignore = "integration"]
async fn a_dead_manager_turn_whose_backend_is_absent_at_start_reports_to_its_parent()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent-manager", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child-manager", Some(&parent.id), TaskProfile::Manager, None).await?;
  let run_id = "run-refused-turn";
  refused_run(&stack, &child.id, run_id, RunKind::ManagerTurn).await?;
  stack.launch(&child.id, run_id, DEAD_PID, DEAD_PID_START).await?;

  stack.node_pass(&child.id).await?;
  assert_eq!(stack.wait_terminal(&child.id, run_id).await?, RunOutcomeKind::Failed);
  let run =
    stack.store().read_run_sync(&child.id, run_id)?.context("the refused turn is recorded")?;
  let error = run.error.as_deref().context("the refused turn records its refusal")?;
  assert!(error.contains(ABSENT_BACKEND_REFUSAL), "{error}");
  settle_until(|| {
    Ok(stack.child_reports(&parent.id)?.iter().any(|report| report["outcome"] == "failed"))
  })
  .await?;
  let report = stack
    .child_reports(&parent.id)?
    .into_iter()
    .find(|report| report["outcome"] == "failed")
    .context("the parent hears the refused turn")?;
  assert_eq!(report["child_session_id"], child.id.as_str());
  let summary = report["summary"].as_str().context("the child report carries a summary")?;
  assert!(summary.contains(ABSENT_BACKEND_REFUSAL), "{report}");
  Ok(())
}

/// A refused manager turn's report names the later turn that goes on, when that turn is queued at the refusal: the
/// parent then does not dispatch the same work again.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_manager_turn_names_the_later_turn_that_goes_on() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent-manager", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child-manager", Some(&parent.id), TaskProfile::Manager, None).await?;
  stack.dispatch.set_executor(None);
  let run_id = "run-refused-turn";
  refused_run(&stack, &child.id, run_id, RunKind::ManagerTurn).await?;
  stack.launch(&child.id, run_id, DEAD_PID, DEAD_PID_START).await?;
  stack.queue_run(&child.id, "run-later-turn", RunKind::ManagerTurn).await?;

  stack.node_pass(&child.id).await?;
  settle_until(|| {
    Ok(stack.child_reports(&parent.id)?.iter().any(|report| report["outcome"] == "failed"))
  })
  .await?;
  let report = stack
    .child_reports(&parent.id)?
    .into_iter()
    .find(|report| report["outcome"] == "failed")
    .context("the parent hears the refused turn")?;
  let summary = report["summary"].as_str().context("the child report carries a summary")?;
  assert!(summary.starts_with("this turn could not start: "), "{summary}");
  assert!(summary.contains(ABSENT_BACKEND_REFUSAL), "{summary}");
  assert!(summary.ends_with("; a later turn of the same session goes on"), "{summary}");
  Ok(())
}

/// A live run whose backend `backends.options` no longer names is ended at the boot that finds it: its process is
/// stopped before the run closes failed, and its parent gets the refusal in a child report.
/// A live run whose backend is absent at start-up: the refusal closes the run. Its process ends when it names the
/// server's home, and it is left running when it names another home, whose copied record the server must not signal.
async fn refused_live_run_at_start(names_server_home: bool) -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  let other_home = tempfile::tempdir()?;
  let stand_in_home = if names_server_home { stack.home.path() } else { other_home.path() };
  let run_id = if names_server_home { "run-refused-live" } else { "run-refused-foreign" };
  refused_run(&stack, &worker_id, run_id, RunKind::Work).await?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stand_in_home)
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let identity = identity::pin_process_identity(live.id());
  let pid_start = identity.pid_start.expect("the live process has a stat line");
  stack.launch(&worker_id, run_id, live.id(), &pid_start).await?;

  stack.node_pass(&worker_id).await?;
  assert_refused_run_closed(&stack, &manager_id, &worker_id, run_id).await?;
  if names_server_home {
    settle_until(|| Ok(live.try_wait()?.is_some())).await?;
  } else {
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(live.try_wait()?.is_none(), "a process of another home is left running");
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_live_run_whose_backend_is_absent_at_start_ends_its_process_and_closes_failed()
-> anyhow::Result<()> {
  refused_live_run_at_start(true).await
}

/// The copied record of a second home names a live process that another home started.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_run_of_another_home_whose_backend_is_absent_survives_start_up_recovery()
-> anyhow::Result<()> {
  refused_live_run_at_start(false).await
}

const REPO: &str = "/synthetic/repo";
/// A successful work run with real repo, branch and worktree provenance.
async fn finished_work_run(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
  worktree: &Path,
  started_at: Option<&str>,
) -> anyhow::Result<()> {
  let record = RunRecord {
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    started_at: started_at.map(UtcDateTime::parse).transpose()?,
    ..queued_work(session_id, run_id)
  };
  stack.register_with_task_spec(record, "synthetic implement task").await?;
  stack.finish(session_id, run_id, RunOutcomeKind::Success).await?;
  Ok(())
}

/// A review of `work_run_id` that ended with `outcome`.
async fn review_of(
  stack: &Stack,
  session_id: &str,
  review_id: &str,
  work_run_id: &str,
  outcome: RunOutcomeKind,
  backend: &str,
) -> anyhow::Result<()> {
  let record = RunRecord {
    backend: Some(backend.to_string()),
    model: Some(format!("{backend}-model")),
    review_of_run_id: Some(work_run_id.to_string()),
    ..queued_run(session_id, review_id, RunKind::Review)
  };
  stack.register(record).await?;
  stack.finish(session_id, review_id, outcome).await?;
  Ok(())
}

/// The first review attempt recorded by the live review spawner, including the work count later attempts must reuse.
async fn first_review_of(
  stack: &Stack,
  session_id: &str,
  work_run_id: &str,
  outcome: RunOutcomeKind,
  backend: &str,
  work_commits: u64,
) -> anyhow::Result<String> {
  let review_id =
    charliebot_store::control_events::stable_run_id(session_id, &format!("review:{work_run_id}:1"));
  let record = RunRecord {
    backend: Some(backend.to_string()),
    model: Some(format!("{backend}-model")),
    review_of_run_id: Some(work_run_id.to_string()),
    work_commits: Some(work_commits),
    ..queued_run(session_id, &review_id, RunKind::Review)
  };
  stack.register(record).await?;
  stack.finish(session_id, &review_id, outcome).await?;
  Ok(review_id)
}

async fn failed_review_with_succeeded_retry(
  stack: &Stack,
  session_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
  worktree: &Path,
) -> anyhow::Result<()> {
  finished_work_run(stack, session_id, "run-work", repo, branch, worktree, None).await?;
  first_review_of(stack, session_id, "run-work", RunOutcomeKind::Failed, "fake2", 0).await?;
  let retry_id = control_events::stable_run_id(session_id, "review:run-work:2");
  let retry = RunRecord {
    kind: RunKind::Review,
    backend: Some("fake3".to_string()),
    model: Some("fake3-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    work_commits: Some(0),
    ..queued_run(session_id, &retry_id, RunKind::Review)
  };
  stack.register(retry).await?;
  stack.record_terminal(session_id, &retry_id, RunOutcomeKind::Success).await?;
  Ok(())
}

fn test_access_key(stack: &Stack) -> anyhow::Result<()> {
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  Ok(())
}

fn worktree(
  repo: &SyntheticRepo,
  stack: &Stack,
  _session_id: &str,
  run_id: &str,
) -> anyhow::Result<(String, PathBuf)> {
  let branch = format!("task/{run_id}");
  let path = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(&branch));
  repo.add_worktree(&path, &branch)?;
  Ok((branch, path))
}

fn synthetic_repo_without_push() -> anyhow::Result<SyntheticRepo> {
  let dir = tempfile::tempdir()?;
  let repo = dir.path().join("repo");
  let origin = dir.path().join("origin.git");
  std::fs::create_dir(&repo)?;
  let run_git = |path: &Path, args: &[&str]| -> anyhow::Result<()> {
    let output = Command::new("git").arg("-C").arg(path).args(args).output()?;
    anyhow::ensure!(
      output.status.success(),
      "git {args:?} failed in {}: {}",
      path.display(),
      String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
  };
  run_git(&repo, &["init", "-q", "-b", "main"])?;
  run_git(&repo, &["config", "user.email", "synthetic@example.test"])?;
  run_git(&repo, &["config", "user.name", "Synthetic"])?;
  std::fs::write(repo.join("README.md"), "synthetic repository\n")?;
  run_git(&repo, &["add", "README.md"])?;
  run_git(&repo, &["commit", "-q", "-m", "synthetic seed"])?;
  let cloned = Command::new("git").args(["clone", "--bare"]).arg(&repo).arg(&origin).output()?;
  anyhow::ensure!(
    cloned.status.success(),
    "git clone --bare failed: {}",
    String::from_utf8_lossy(&cloned.stderr)
  );
  run_git(&repo, &["remote", "add", "origin", origin.to_str().context("origin path is UTF-8")?])?;
  run_git(&repo, &["fetch", "origin", "main"])?;
  Ok(SyntheticRepo { _dir: dir, repo, origin })
}

/// Commit one empty change on *worktree*'s branch: a work run that delivers carries a commit of its own.
fn commit_work(worktree: &Path) -> anyhow::Result<()> {
  let output = Command::new("git")
    .arg("-C")
    .arg(worktree)
    .args(["commit", "--allow-empty", "-m", "synthetic work"])
    .output()?;
  anyhow::ensure!(
    output.status.success(),
    "git commit failed in {}: {}",
    worktree.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  Ok(())
}

fn child_reports(stack: &Stack, manager_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_events(manager_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::CHILD_REPORT))
      .map(|event| event.to_value())
      .collect(),
  )
}

fn repo_commit(repo: &SyntheticRepo, branch: &str) -> anyhow::Result<String> {
  let output =
    Command::new("git").arg("-C").arg(&repo.repo).args(["rev-parse", branch]).output()?;
  anyhow::ensure!(output.status.success(), "git rev-parse {branch} failed");
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// Writes the landing record that `charliebot land` leaves once `branch`'s commit is on the base, so the task's
/// `landed:` completion claim has the record that verifies it.
fn record_landing(
  stack: &Stack,
  session_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
) -> anyhow::Result<()> {
  let sha = repo_commit(repo, branch)?;
  repo.name_origin_as_github()?;
  // A push dated before the branch's last commit does not verify, so the push is stamped now.
  let pushed_at = UtcDateTime::now().to_str();
  let record = json!({
    "state": "landed",
    "repo": "synthetic/repo",
    "base": "main",
    "sha": sha,
    "pr_url": null,
    "checks": [],
    "head_pushed_at": pushed_at,
    "pushed_at": pushed_at,
    "rebase_retries": 0,
    "queue_ref": null,
    "base_before": null,
    "fix_rounds": 0,
    "prior_write": null,
    "new_failures": null,
    "screenshot_check": null,
    "error": null
  });
  std::fs::write(stack.store().session_dir(session_id).join("landing.json"), record.to_string())?;
  Ok(())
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
    let run = stack
      .store()
      .read_run_sync(session_id, run_id)?
      .context("run record exists while waiting")?;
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

fn queued_work(session_id: &str, run_id: &str) -> RunRecord {
  queued_run(session_id, run_id, RunKind::Work)
}

fn queued_run(session_id: &str, run_id: &str, kind: RunKind) -> RunRecord {
  RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(session_id, run_id, kind)
  }
}

fn run_ids_of_kind(stack: &Stack, session_id: &str, kind: RunKind) -> anyhow::Result<Vec<String>> {
  Ok(
    stack
      .run_records(session_id)?
      .into_iter()
      .filter(|run| run.kind == kind)
      .map(|run| run.id)
      .collect(),
  )
}

fn closes_of(stack: &Stack, session_id: &str) -> anyhow::Result<usize> {
  Ok(
    stack
      .run_events(session_id)?
      .iter()
      .filter(|event| event["type"].as_str() == Some("task_closed"))
      .count(),
  )
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_never_rereviews_a_successfully_reviewed_work_run() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-reviewed")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-reviewed", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-done", "run-reviewed", RunOutcomeKind::Success, "fake2")
    .await?;

  for _round in 0..2 {
    stack.node_pass(&worker.id).await?;
    assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Review)?, ["review-done"]);
  }
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_spawns_no_review_for_a_superseded_work_run_on_a_closed_task() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work-late")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(
    &stack,
    &worker.id,
    "run-work-early",
    &repo,
    &branch,
    &worktree,
    Some("2026-10-18T09:00:00Z"),
  )
  .await?;
  finished_work_run(
    &stack,
    &worker.id,
    "run-work-late",
    &repo,
    &branch,
    &worktree,
    Some("2026-10-18T09:30:00Z"),
  )
  .await?;
  review_of(&stack, &worker.id, "review-done", "run-work-late", RunOutcomeKind::Success, "fake2")
    .await?;

  for _round in 0..2 {
    stack.node_pass(&worker.id).await?;
  }
  assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Review)?, ["review-done"]);
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_no_failed_review_report_for_a_closed_task() -> anyhow::Result<()> {
  let repo = synthetic_repo_without_push()?;
  let options = vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")];
  let pool = vec!["fake2".to_string()];
  let stack = Stack::start_with(options.clone(), pool.clone()).await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  let review_id = control_events::stable_run_id(&worker.id, "review:run-work:1");
  stack
    .register(RunRecord {
      kind: RunKind::Review,
      backend: Some("fake2".to_string()),
      model: Some("fake2-model".to_string()),
      review_of_run_id: Some("run-work".to_string()),
      repo_path: Some(repo.repo.to_string_lossy().into_owned()),
      base_branch: Some("main".to_string()),
      branch_name: Some(branch),
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      work_commits: Some(0),
      ..queued_run(&worker.id, &review_id, RunKind::Review)
    })
    .await?;
  stack.record_terminal(&worker.id, &review_id, RunOutcomeKind::Failed).await?;
  stack.close(&worker.id, "close-after-failed-review").await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  let rebooted = Stack::start_on_home(Arc::clone(&stack.home), options, pool).await?;
  rebooted.node_pass(&worker.id).await?;
  assert!(
    child_reports(&rebooted, &manager.id)?.is_empty(),
    "closed-task replay emits no child report"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_does_not_report_a_superseded_failed_review_after_its_retry_succeeds()
-> anyhow::Result<()> {
  let repo = synthetic_repo_without_push()?;
  let options = vec![
    script_option("fake", "exit 0"),
    script_option("fake2", "exit 0"),
    script_option("fake3", "exit 0"),
  ];
  let pool = vec!["fake2".to_string(), "fake3".to_string()];
  let stack = Stack::start_with(options.clone(), pool.clone()).await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  failed_review_with_succeeded_retry(&stack, &worker.id, &repo, &branch, &worktree).await?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Continue after review.", "user", json!({}))
    .await?;

  let rebooted = Stack::start_on_home(Arc::clone(&stack.home), options, pool).await?;
  rebooted.node_pass(&worker.id).await?;
  assert_eq!(rebooted.store().task_state(&worker.id)?, "open");
  assert!(
    child_reports(&rebooted, &manager.id)?.is_empty(),
    "superseded failed review emits no child report"
  );
  Ok(())
}

/// The backends of the review replay tests: the worker's implement run and its reviews run on `fake2`.
fn review_replay_backends() -> (Vec<BackendOption>, Vec<String>) {
  (
    vec![script_option("fake", "exit 0"), script_option("fake2", "exit 0")],
    vec!["fake2".to_string()],
  )
}

/// A worker whose work run `run-work` finished and whose reviews, one per entry of `outcomes`, a crash left unfollowed:
/// each review's terminal fact is recorded with no follow-up behind it. Review `index` (from 1) started at `10:{index}`,
/// so the last review in `reviews` is the newest.
struct CrashedReviews {
  stack: Stack,
  manager: String,
  worker: String,
  reviews: Vec<String>,
}

async fn crashed_reviews(
  outcomes: &[RunOutcomeKind],
) -> anyhow::Result<(SyntheticRepo, CrashedReviews)> {
  let repo = synthetic_repo_without_push()?;
  let (options, pool) = review_replay_backends();
  let stack = Stack::start_with(options, pool).await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  let mut reviews = Vec::new();
  for (index, &outcome) in (1..).zip(outcomes) {
    let review_id = control_events::stable_run_id(&worker.id, &format!("review:run-work:{index}"));
    let record = RunRecord {
      backend: Some("fake2".to_string()),
      model: Some("fake2-model".to_string()),
      review_of_run_id: Some("run-work".to_string()),
      started_at: Some(UtcDateTime::parse(&format!("2026-10-18T10:{index:02}:00Z"))?),
      repo_path: Some(repo.repo.to_string_lossy().into_owned()),
      base_branch: Some("main".to_string()),
      branch_name: Some(branch.clone()),
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      work_commits: Some(0),
      ..queued_run(&worker.id, &review_id, RunKind::Review)
    };
    stack.register(record).await?;
    stack.record_terminal(&worker.id, &review_id, outcome).await?;
    reviews.push(review_id);
  }
  Ok((repo, CrashedReviews { stack, manager: manager.id, worker: worker.id, reviews }))
}

/// A restart replays one of several successful reviews of one work run: the newest, which owes the work run's
/// follow-up. The older reviews are superseded, so the pass neither runs nor counts them. The pass counts two
/// follow-ups: the work run's and the newest review's.
#[tokio::test]
#[ignore = "integration"]
async fn restart_replays_only_the_newest_of_several_successful_reviews() -> anyhow::Result<()> {
  let (_repo, crashed) = crashed_reviews(&[RunOutcomeKind::Success; 5]).await?;
  let (options, pool) = review_replay_backends();
  let rebooted = Stack::start_on_home(Arc::clone(&crashed.stack.home), options, pool).await?;

  let counters = rebooted.node_pass(&crashed.worker).await?;
  assert_eq!(
    counters.followups, 2,
    "the work run and the newest review replay, and no other review: {counters:?}"
  );
  Ok(())
}

/// A restart delivers the newest review's follow-up once. The work run's report reaches the manager on the first pass
/// and names the review that delivered it, and a second pass delivers nothing more.
#[tokio::test]
#[ignore = "integration"]
async fn restart_delivers_the_newest_review_follow_up_once() -> anyhow::Result<()> {
  let (_repo, crashed) = crashed_reviews(&[RunOutcomeKind::Success; 5]).await?;
  let (options, pool) = review_replay_backends();
  let rebooted = Stack::start_on_home(Arc::clone(&crashed.stack.home), options, pool).await?;

  rebooted.node_pass(&crashed.worker).await?;
  let reports = child_reports(&rebooted, &crashed.manager)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  let newest = crashed.reviews.last().context("five reviews were recorded")?;
  let summary = reports[0]["summary"].as_str().context("the report carries its summary")?;
  assert!(summary.contains(newest.as_str()), "the report names the newest review: {summary}");

  rebooted.node_pass(&crashed.worker).await?;
  assert_eq!(
    child_reports(&rebooted, &crashed.manager)?.len(),
    1,
    "a second pass delivers no second report"
  );
  Ok(())
}

/// A restart delivers an earlier success whose follow-up a crash interrupted, though a later review failed. The later
/// review's replay sends no report while that success stands, so the earlier review's replay delivers it, once.
#[tokio::test]
#[ignore = "integration"]
async fn restart_delivers_an_earlier_success_that_a_later_failed_review_does_not_supersede()
-> anyhow::Result<()> {
  let (_repo, crashed) =
    crashed_reviews(&[RunOutcomeKind::Success, RunOutcomeKind::Failed]).await?;
  let (options, pool) = review_replay_backends();
  let rebooted = Stack::start_on_home(Arc::clone(&crashed.stack.home), options, pool).await?;

  rebooted.node_pass(&crashed.worker).await?;
  let reports = child_reports(&rebooted, &crashed.manager)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  let earlier = crashed.reviews.first().context("two reviews were recorded")?;
  let summary = reports[0]["summary"].as_str().context("the report carries its summary")?;
  assert!(summary.contains(earlier.as_str()), "the report names the earlier success: {summary}");

  rebooted.node_pass(&crashed.worker).await?;
  assert_eq!(
    child_reports(&rebooted, &crashed.manager)?.len(),
    1,
    "a second pass delivers no second report"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_reviews_only_the_newest_unreviewed_work_run_on_an_open_task() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![script_option("fake", "exit 0"), script_option("fake2", &result_script("review ok"))],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (early_branch, early_worktree) = worktree(&repo, &stack, &worker.id, "run-work-early")?;
  let (late_branch, late_worktree) = worktree(&repo, &stack, &worker.id, "run-work-late")?;
  finished_work_run(
    &stack,
    &worker.id,
    "run-work-early",
    &repo,
    &early_branch,
    &early_worktree,
    Some("2026-10-18T09:00:00Z"),
  )
  .await?;
  finished_work_run(
    &stack,
    &worker.id,
    "run-work-late",
    &repo,
    &late_branch,
    &late_worktree,
    Some("2026-10-18T09:30:00Z"),
  )
  .await?;
  let guard = ProcessGroupGuard::new();

  stack.node_pass(&worker.id).await?;
  let reviews = run_ids_of_kind(&stack, &worker.id, RunKind::Review)?;
  assert_eq!(reviews.len(), 1);
  let review =
    stack.store().read_run_sync(&worker.id, &reviews[0])?.expect("replayed review is recorded");
  assert_eq!(review.review_of_run_id.as_deref(), Some("run-work-late"));
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &review.id).await?, RunOutcomeKind::Success);
  stack.node_pass(&worker.id).await?;
  assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Review)?.len(), 1);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_uses_the_writer_when_it_is_the_only_selectable_reviewer() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;

  stack.node_pass(&worker.id).await?;
  let reviews = run_ids_of_kind(&stack, &worker.id, RunKind::Review)?;
  assert_eq!(reviews.len(), 1);
  let review = stack
    .store()
    .read_run_sync(&worker.id, &reviews[0])?
    .expect("writer fallback review is recorded");
  assert_eq!(review.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(review.backend.as_deref(), Some(BACKEND_ID));
  let reports = child_reports(&stack, &manager.id)?;
  assert!(reports.is_empty());
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_spawns_no_review_behind_a_registered_unstarted_work_run() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with_min_free_disk_gib(
    vec![script_option(BACKEND_ID, "exit 0")],
    vec![BACKEND_ID.to_string()],
    i64::MAX,
  )
  .await?;
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work-early")?;
  finished_work_run(&stack, &worker.id, "run-work-early", &repo, &branch, &worktree, None).await?;
  stack.queue_run(&worker.id, "run-work-queued", RunKind::Work).await?;

  stack.boot().await?;
  let held = (worker.id.clone(), "run-work-queued".to_string());
  settle_until(|| Ok(stack.adapter.held_runs().contains(&held))).await?;
  assert!(run_ids_of_kind(&stack, &worker.id, RunKind::Review)?.is_empty());
  let queued = stack
    .store()
    .read_run_sync(&worker.id, "run-work-queued")?
    .expect("the queued run is recorded");
  assert_eq!(queued.pid, None);
  let events = stack.run_events(&worker.id)?;
  assert_eq!(run_records::terminal_outcome(&events, "run-work-queued")?, None);
  // A low-disk hold keeps the run queued with no stop request, so the boot pass starts no review behind it.
  assert!(!events.iter().any(|event| {
    event["type"].as_str() == Some(event_types::RUN_STOP_REQUESTED)
      && event["run_id"].as_str() == Some("run-work-queued")
  }));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_closed_task_skips_landing() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-done", "run-work", RunOutcomeKind::Success, "fake2")
    .await?;
  stack.close(&worker.id, "close-1").await?;

  let facts = stack.run_events(&worker.id)?.len();
  stack.node_pass(&worker.id).await?;
  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert_eq!(stack.run_events(&worker.id)?.len(), facts);
  assert!(!worktree.exists(), "closed completed work is cleaned up");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_reopened_task_reproves_landing() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-done", "run-work", RunOutcomeKind::Success, "fake2")
    .await?;
  stack.close(&worker.id, "close-1").await?;
  stack
    .completion
    .restore_task(&worker.id, "reopen-1", "recheck the delivery", &CallerIdentity::Operator)
    .await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_open_task_landing_unchanged() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-done", "run-work", RunOutcomeKind::Success, "fake2")
    .await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "completed");
  let landed_ref = format!("landed:origin/main@{}", repo_commit(&repo, &branch)?);
  assert!(reports[0]["result_refs"].as_array().unwrap().iter().any(|value| value == &landed_ref));
  Ok(())
}

/// A manager and a worker whose work run is finished and whose review passed, with the landing still waiting, on a
/// server that is not ready: its boot pass defers the landing read. Returns the stack, the manager's and the worker's
/// ids, the repo and the landed branch.
async fn worker_landing_before_ready(
  home: Arc<TempDir>,
) -> anyhow::Result<(Stack, String, String, SyntheticRepo, String)> {
  let repo = SyntheticRepo::create()?;
  let options = vec![script_option(BACKEND_ID, "exit 0")];
  let stack =
    Stack::start_on_home_before_ready(home, options, vec![BACKEND_ID.to_string()]).await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-done", "run-work", RunOutcomeKind::Success, "fake2")
    .await?;
  Ok((stack, manager.id, worker.id, repo, branch))
}

/// Polls the manager's child reports until `count` of them arrive, and fails after 30 s.
async fn wait_for_child_reports(
  stack: &Stack,
  manager_id: &str,
  count: usize,
) -> anyhow::Result<()> {
  let deadline = Instant::now() + Duration::from_secs(30);
  while child_reports(stack, manager_id)?.len() < count {
    anyhow::ensure!(Instant::now() < deadline, "no {count} child report within 30 s");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

/// Makes the stack ready the way the boot does: the readiness mark, then the listener's port, which
/// opens right after
/// it. The walk's launches wait for the port, so a test whose launches must run opens it as well.
fn become_ready(stack: &Stack) {
  stack.features.services.startup_stop.mark_ready();
  stack.features.services.open_port();
}

/// Opens the port, then polls until `count` passes have logged their done line, and fails after 30
/// s. A pass logs its
/// done line from its launches, which run once the port is open.
async fn open_port_and_wait_for_done_lines(
  stack: &Stack,
  log: &LogCapture,
  count: usize,
) -> anyhow::Result<()> {
  stack.features.services.open_port();
  let deadline = Instant::now() + Duration::from_secs(30);
  while log.text().matches("task_tree_recovery_done").count() < count {
    anyhow::ensure!(Instant::now() < deadline, "no {count} done line within 30 s");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

/// Asserts that the worker is completed and that the manager holds exactly one report, the landed completion.
fn assert_one_landed_report(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
) -> anyhow::Result<()> {
  assert_eq!(stack.store().task_state(worker_id)?, "completed");
  let reports = child_reports(stack, manager_id)?;
  assert_eq!(reports.len(), 1, "one report: {reports:?}");
  assert_eq!(reports[0]["outcome"], "completed");
  let landed_ref = format!("landed:origin/main@{}", repo_commit(repo, branch)?);
  assert!(reports[0]["result_refs"].as_array().unwrap().iter().any(|value| value == &landed_ref));
  Ok(())
}

/// A boot pass before the listener is bound reads no GitHub verdict: the landing keeps the worker open, and the
/// task settles with one report once the server is ready.
#[tokio::test]
#[ignore = "integration"]
async fn a_landing_waiting_at_boot_settles_once_after_ready() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id, repo, branch) =
    worker_landing_before_ready(Arc::new(tempfile::tempdir()?)).await?;

  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  assert_eq!(stack.store().task_state(&worker_id)?, "open");
  assert!(
    child_reports(&stack, &manager_id)?.is_empty(),
    "the boot pass reports nothing before ready"
  );

  become_ready(&stack);
  wait_for_child_reports(&stack, &manager_id, 1).await?;
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_one_landed_report(&stack, &manager_id, &worker_id, &repo, &branch)
}

/// A server that restarts before its landing verdict settles loses nothing: the next boot defers the same read, and
/// the task still settles with exactly one report.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_before_ready_still_settles_the_landing_once() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let (first, manager_id, worker_id, repo, branch) =
    worker_landing_before_ready(Arc::clone(&home)).await?;
  recovery::recovery_step(Arc::clone(&first.adapter)).await?;
  // The first server dies before it is ready, so its deferred read never runs.
  drop(first);

  let options = vec![script_option(BACKEND_ID, "exit 0")];
  let second =
    Stack::start_on_home_before_ready(home, options, vec![BACKEND_ID.to_string()]).await?;
  recovery::recovery_step(Arc::clone(&second.adapter)).await?;
  assert_eq!(second.store().task_state(&worker_id)?, "open");
  assert!(child_reports(&second, &manager_id)?.is_empty());

  become_ready(&second);
  wait_for_child_reports(&second, &manager_id, 1).await?;
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_one_landed_report(&second, &manager_id, &worker_id, &repo, &branch)
}

/// A review that ended while the server was down drains at boot from its raw log. Its landing read waits for readiness
/// like a replayed one, so the boot pass settles nothing and the ready server settles the landing once.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_review_landing_waits_for_ready() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let options = vec![script_option(BACKEND_ID, "exit 0")];
  let stack = Stack::start_on_home_before_ready(
    Arc::new(tempfile::tempdir()?),
    options,
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  commit_work(&worktree)?;
  repo.publish_worktree(&worktree)?;
  record_landing(&stack, &worker.id, &repo, &branch)?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  let review = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    ..queued_run(&worker.id, "review-drained", RunKind::Review)
  };
  stack.register(review).await?;
  stack.launch(&worker.id, "review-drained", 424_901, "1-424000").await?;
  stage_raw_result(
    &stack.store().run_dir(&worker.id, "review-drained"),
    Duration::from_secs(3600),
  )?;

  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert!(
    child_reports(&stack, &manager.id)?.is_empty(),
    "the boot pass reports nothing before ready"
  );
  assert!(
    !stack.store().run_has_terminal_outcome(&worker.id, "review-drained")?,
    "the dead run's drain waits for the port"
  );

  // The drain is a launch step, so it runs once the port opens after ready, as the server opens it.
  stack.features.services.startup_stop.mark_ready();
  stack.features.services.open_port();
  wait_for_child_reports(&stack, &manager.id, 1).await?;
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_one_landed_report(&stack, &manager.id, &worker.id, &repo, &branch)
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_after_a_failed_review_picks_the_next_preference_backend() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", "exit 0"),
      script_option("fake2", "exit 0"),
      script_option("fake3", &result_script("review ok")),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  test_access_key(&stack)?;
  stack.dispatch.set_executor(None);
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  let first_review_id =
    first_review_of(&stack, &worker.id, "run-work", RunOutcomeKind::Failed, "fake2", 0).await?;
  let guard = ProcessGroupGuard::new();

  stack.node_pass(&worker.id).await?;
  let reviews = run_ids_of_kind(&stack, &worker.id, RunKind::Review)?;
  assert_eq!(reviews.len(), 2);
  let retry_id = reviews
    .iter()
    .find(|run_id| run_id.as_str() != first_review_id)
    .context("retry is registered")?;
  assert_eq!(
    retry_id,
    &charliebot_store::control_events::stable_run_id(&worker.id, "review:run-work:2")
  );
  let retry = stack.store().read_run_sync(&worker.id, retry_id)?.expect("retry record is readable");
  assert_eq!(retry.backend.as_deref(), Some("fake3"));
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// A review re-run after a restart keeps the `calls.review` target: the routed worker's first review ran on a
/// review-pool member, and the re-run stays in that pool instead of moving to the route's pool.
#[tokio::test]
#[ignore = "integration"]
async fn a_review_rerun_after_restart_keeps_the_calls_review_pool() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start_with(
    vec![
      script_option("fake", "exit 0"),
      script_option("fake2", "exit 0"),
      script_option("fake3", &result_script("review ok")),
      script_option("fake4", &result_script("review ok")),
    ],
    vec!["fake2".to_string()],
  )
  .await?;
  test_access_key(&stack)?;
  stack.replace_config(split_pool_config(stack.cfg.as_ref().clone()))?;
  stack.dispatch.set_executor(None);
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  set_route(&stack, &worker.id, &["workpool"]).await?;
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  let first_review_id =
    first_review_of(&stack, &worker.id, "run-work", RunOutcomeKind::Failed, "fake3", 0).await?;
  let guard = ProcessGroupGuard::new();

  stack.node_pass(&worker.id).await?;
  let reviews = run_ids_of_kind(&stack, &worker.id, RunKind::Review)?;
  assert_eq!(reviews.len(), 2);
  let retry_id = reviews
    .iter()
    .find(|run_id| run_id.as_str() != first_review_id)
    .context("retry is registered")?;
  let retry = stack.store().read_run_sync(&worker.id, retry_id)?.expect("retry record is readable");
  assert_eq!(retry.backend.as_deref(), Some("fake4"), "the re-run stays in the calls.review pool");
  assert_eq!(retry.review_of_run_id.as_deref(), Some("run-work"));
  assert_eq!(wait_for_run(&stack, &guard, &worker.id, &retry.id).await?, RunOutcomeKind::Success);
  Ok(())
}

/// A copy of `base` with a work pool (`fake`, `fake2`), a disjoint review pool (`fake3`, `fake4`), and
/// `calls.review` naming the review pool.
fn split_pool_config(mut cfg: CharlieBotConfig) -> CharlieBotConfig {
  let pool = |id: &str, members: &[&str]| PoolConfig {
    id: id.to_string(),
    label: id.to_string(),
    members: members.iter().map(|backend| PoolMember { backend: backend.to_string() }).collect(),
    visible: true,
  };
  cfg.backends.pools =
    vec![pool("workpool", &["fake", "fake2"]), pool("reviewpool", &["fake3", "fake4"])];
  cfg.backends.calls =
    [(CallClass::Review, CallTarget::Backend("reviewpool".to_string()))].into_iter().collect();
  cfg
}

/// Record `backends` as the session's route, as a delegation the router answered leaves it.
async fn set_route(stack: &Stack, session_id: &str, backends: &[&str]) -> anyhow::Result<()> {
  let fields = Map::from_iter([(
    "route".to_string(),
    json!({"backends": backends, "reason": "synthetic route"}),
  )]);
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .update_task_slot_fields_locked(
      &guard,
      session_id,
      charliebot_agents::backend_pool::METADATA_OWNER,
      fields,
    )
    .await?;
  Ok(())
}

/// Append one run's events log, as the worker writes it: one JSON object per line.
fn write_run_events(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  events: &[Value],
) -> anyhow::Result<()> {
  let path = stack.store().run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
  std::fs::create_dir_all(path.parent().context("a run events log has a run directory")?)?;
  let text: String = events.iter().map(|event| format!("{event}\n")).collect();
  std::fs::write(path, text)?;
  Ok(())
}

/// A page answer whose question 5 is none, so the cold-read gate passes it and its report carries no FAIL line.
const COLD_ANSWER: &str =
  "(1) answered.\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none";

/// A cold-read child of `manager` over a page file in `dir`, with the page's sha256 as its report states it.
async fn cold_read_child(
  stack: &Stack,
  manager: &SessionMetadata,
  dir: &Path,
) -> anyhow::Result<(SessionMetadata, PathBuf, String)> {
  let page = dir.join("page.html");
  let text = "<html><body><p>sitrep body</p></body></html>";
  std::fs::write(&page, text)?;
  let worker = stack
    .node("cold-read", Some(&manager.id), TaskProfile::Worker, Some(cold_read_spec(&page)))
    .await?;
  Ok((worker, page, charliebot_core::text_repr::sha256_hex(text)))
}

/// A cold-read run that succeeded and whose delivery a crash cut is replayed: the parent gets the report body and the
/// child closes. A repeated pass lands nothing twice.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_a_lost_cold_read_delivery() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, page, digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold", RunKind::Work).await?;
  write_run_events(
    &stack,
    &worker.id,
    "run-cold",
    &[json!({"type": "result", "result": COLD_ANSWER})],
  )?;
  stack.finish(&worker.id, "run-cold", RunOutcomeKind::Success).await?;

  stack.boot().await?;
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(report["outcome"], "completed");
  assert_eq!(
    report["summary"],
    format!(
      "cold read of {}\npage sha256 {digest}\nbackend fake\nre-read points: 0\n{COLD_ANSWER}\n\n{COLD_ANSWER}\n\ncharliebot session conclusion --session {} --run run-cold",
      page.display(),
      worker.id
    )
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");

  // A repeated pass lands nothing twice.
  stack.boot().await?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(stack.run_records(&worker.id)?.len(), 1);
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

/// A page answer whose CODES line lists one term, so its record is written.
const COLD_ANSWER_CODED: &str =
  "(1) answered.\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) CODES: F12\n(8) none";

/// The page reads recorded in `session_id`'s chat log.
fn cold_read_checks(stack: &Stack, session_id: &str) -> anyhow::Result<usize> {
  Ok(
    stack
      .store()
      .load_chat_events_sync(session_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::COLD_READ_CHECK))
      .count(),
  )
}

/// An answer whose CODES line is missing is not recorded, and the record's error does not stop the close: the child
/// closes, its report to the open parent states the error verbatim, and no reread follows on another model.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_cold_read_unrecorded_answer_closes_and_reports_the_error() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let artifacts = stack.home.path().join("sessions").join(&manager.id).join("artifacts");
  std::fs::create_dir_all(&artifacts)?;
  let (worker, page, digest) = cold_read_child(&stack, &manager, &artifacts).await?;
  stack.queue_run(&worker.id, "run-cold", RunKind::Work).await?;
  write_run_events(
    &stack,
    &worker.id,
    "run-cold",
    &[json!({"type": "result", "result": COLD_ANSWER})],
  )?;
  stack.finish(&worker.id, "run-cold", RunOutcomeKind::Success).await?;

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert_eq!(
    run_ids_of_kind(&stack, &worker.id, RunKind::Work)?,
    ["run-cold"],
    "no reread follows"
  );
  assert_eq!(cold_read_checks(&stack, &manager.id)?, 0, "an unrecorded answer writes no record");
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  let summary = report["summary"].as_str().unwrap_or_default();
  let expected_head = format!(
    "cold read of {}\npage sha256 {digest}\nbackend fake\n\
     the answer was not recorded: the cold-read answer has no `CODES:` line; the answer:\n(1) answered.",
    page.display()
  );
  assert!(summary.starts_with(&expected_head), "{summary}");
  Ok(())
}

/// A closed cold-read child replays at boot without a second record: its one read stays one record, and the replay
/// logs no record error.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replay_of_a_closed_cold_read_writes_no_second_record() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _guard = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let artifacts = stack.home.path().join("sessions").join(&manager.id).join("artifacts");
  std::fs::create_dir_all(&artifacts)?;
  let (worker, _page, _digest) = cold_read_child(&stack, &manager, &artifacts).await?;
  stack.queue_run(&worker.id, "run-cold", RunKind::Work).await?;
  write_run_events(
    &stack,
    &worker.id,
    "run-cold",
    &[json!({"type": "result", "result": COLD_ANSWER_CODED})],
  )?;
  stack.finish(&worker.id, "run-cold", RunOutcomeKind::Success).await?;
  stack.boot().await?;
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert_eq!(cold_read_checks(&stack, &manager.id)?, 1);

  let replay_from = log.text().len();
  stack.boot().await?;

  assert_eq!(cold_read_checks(&stack, &manager.id)?, 1, "the replay writes no second record");
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  let replay_log = log.text()[replay_from..].to_string();
  assert!(
    !replay_log.contains("task_recovery_node_failed")
      && !replay_log.contains("cold_read_record_failed"),
    "{replay_log}"
  );
  Ok(())
}

/// A parent chat log holding a native transcript user event must not fail the child's recovery pass.
///
/// The native event carries `message.content` as a plain string. Delivering the child's report primes the
/// parent's aggregator; a failed prime leaves the child unrecovered and the boot pass without its marker.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_accepts_native_user_events_with_string_content() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _guard = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  stack
    .store()
    .append_chat_event(
      &manager.id,
      json!({
        "type": "user",
        "message": {"role": "user", "content": "synthetic native prompt"},
        "parentUuid": null,
        "sessionId": manager.id,
        "uuid": "synthetic-native-event",
        "timestamp": "2026-01-01T00:00:00Z",
      }),
    )
    .await?;
  let dir = tempfile::tempdir()?;
  let (worker, _page, _digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold", RunKind::Work).await?;
  write_run_events(
    &stack,
    &worker.id,
    "run-cold",
    &[json!({"type": "result", "result": COLD_ANSWER})],
  )?;
  stack.finish(&worker.id, "run-cold", RunOutcomeKind::Success).await?;

  stack.boot().await?;

  assert!(!log.text().contains("task_recovery_node_failed"), "{}", log.text());
  assert!(boot_marker_path(&stack).exists(), "a clean pass writes the boot marker");
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

/// A failed cold-read run whose chain a crash cut with one backend left. The replay records the attempt, starts the
/// retry on the next pool backend, and the retry's answer delivers the report.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_a_lost_cold_read_failure_chain() -> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option(BACKEND_ID, "exit 0"), script_option("fake2", &result_script(COLD_ANSWER))],
    vec!["fake2".to_string()],
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, page, digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold-1", RunKind::Work).await?;
  stack.finish(&worker.id, "run-cold-1", RunOutcomeKind::Failed).await?;

  stack.boot().await?;
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  assert_eq!(
    report["summary"],
    format!(
      "cold read of {}\npage sha256 {digest}\nattempt fake failed: run run-cold-1 failed without a reportable output\nbackend fake2\nre-read points: 0\n{COLD_ANSWER}\n\n{COLD_ANSWER}\n\ncharliebot session conclusion --session {} --run {}",
      page.display(),
      worker.id,
      run_ids_of_kind(&stack, &worker.id, RunKind::Work)?[1]
    )
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");

  // A repeated pass lands nothing twice.
  stack.boot().await?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Work)?.len(), 2);
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

/// With no backend left, the replay reports the parent with the attempt line and the all-failed trailer, and the
/// report's delivery archives the child. A repeated pass lands nothing twice.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_a_lost_cold_read_all_failed_report() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, page, digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold-1", RunKind::Work).await?;
  stack.finish(&worker.id, "run-cold-1", RunOutcomeKind::Failed).await?;

  stack.boot().await?;
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(report["outcome"], "failed");
  assert_eq!(
    report["summary"],
    format!(
      "cold read of {}\npage sha256 {digest}\nattempt fake failed: run run-cold-1 failed without a reportable output\n\
       every model failed (1 tried)",
      page.display()
    )
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  let closes = stack.closes(&worker.id)?;
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["outcome"], "archived");
  assert_eq!(closes[0]["actor"], "system");
  assert_eq!(closes[0]["request_id"], "unsuccessful:run-cold-1");

  // A repeated pass lands nothing twice.
  stack.boot().await?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(stack.run_records(&worker.id)?.len(), 1);
  assert_eq!(stack.closes(&worker.id)?.len(), 1);
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  Ok(())
}

/// An interrupted cold-read run reports at replay exactly as the live chain's fall-through does, never through the
/// next-backend retry. The report's delivery archives the child. A repeated pass lands nothing twice.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_a_lost_cold_read_interrupted_report() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, _page, _digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold-1", RunKind::Work).await?;
  stack.finish(&worker.id, "run-cold-1", RunOutcomeKind::Interrupted).await?;

  stack.boot().await?;
  let outcomes = stack
    .child_reports(&manager.id)?
    .iter()
    .map(|report| report["outcome"].clone())
    .collect::<Vec<_>>();
  assert_eq!(outcomes, [json!("interrupted")]);
  assert_eq!(
    run_ids_of_kind(&stack, &worker.id, RunKind::Work)?,
    ["run-cold-1"],
    "no retry run follows"
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  let closes = stack.closes(&worker.id)?;
  assert_eq!(closes.len(), 1);
  assert_eq!(closes[0]["actor"], "system");
  assert_eq!(closes[0]["request_id"], "unsuccessful:run-cold-1");
  assert_eq!(closes[0]["summary"], "run run-cold-1 ended interrupted; archived by the server");

  // A repeated pass lands nothing twice.
  stack.boot().await?;
  assert_eq!(stack.child_reports(&manager.id)?.len(), 1);
  assert_eq!(stack.closes(&worker.id)?.len(), 1);
  Ok(())
}

/// A failed cold-read run whose retry a crash left registered but unlaunched. The replay launches the queued retry and
/// never re-drives the failed attempt's chain, so there is one retry run and one report.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_cold_read_failure_with_a_registered_retry_never_double_retries()
-> anyhow::Result<()> {
  let stack = Stack::start_with(
    vec![script_option(BACKEND_ID, "exit 0"), script_option("fake2", &result_script(COLD_ANSWER))],
    vec!["fake2".to_string()],
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, page, digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold-1", RunKind::Work).await?;
  stack.finish(&worker.id, "run-cold-1", RunOutcomeKind::Failed).await?;
  let retry = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    ..synthetic_run(&worker.id, "run-cold-2", RunKind::Work)
  };
  stack.register(retry).await?;

  stack.boot().await?;
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  let report = last_child_report(&stack, &manager.id)?;
  assert_eq!(report["outcome"], "completed");
  assert_eq!(
    report["summary"],
    format!(
      "cold read of {}\npage sha256 {digest}\nbackend fake2\nre-read points: 0\n{COLD_ANSWER}\n\n{COLD_ANSWER}\n\ncharliebot session conclusion --session {} --run {}",
      page.display(),
      worker.id,
      run_ids_of_kind(&stack, &worker.id, RunKind::Work)?[1]
    )
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  assert_eq!(run_ids_of_kind(&stack, &worker.id, RunKind::Work)?, ["run-cold-1", "run-cold-2"]);
  Ok(())
}

/// A reader fault on a cold-read child that was archived before the boot pass. The replay settles the attempt with no
/// retry: the pool has backends the attempt did not try, so a retry would register on the archived child and be
/// withheld.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_cold_read_reader_fault_on_an_archived_child_registers_no_retry()
-> anyhow::Result<()> {
  let fault = "(1) answered.\n(2) none\n(3) none\n(4) none\n(5) The page used two terms I had to look up.\n(6) none\n(7) none\n(8) none";
  let stack = Stack::start_with(
    vec![
      script_option(BACKEND_ID, "exit 0"),
      script_option("fake2", &result_script(COLD_ANSWER)),
      script_option("fake3", &result_script(COLD_ANSWER)),
    ],
    vec!["fake2".to_string(), "fake3".to_string()],
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
  let dir = tempfile::tempdir()?;
  let (worker, _page, _digest) = cold_read_child(&stack, &manager, dir.path()).await?;
  stack.queue_run(&worker.id, "run-cold-1", RunKind::Work).await?;
  write_run_events(
    &stack,
    &worker.id,
    "run-cold-1",
    &[json!({"type": "result", "result": fault})],
  )?;
  stack.finish(&worker.id, "run-cold-1", RunOutcomeKind::Success).await?;
  stack
    .completion
    .archive_subtree(
      &worker.id,
      Some("archive-cold"),
      "archived",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await?;

  stack.boot().await?;
  assert_eq!(
    run_ids_of_kind(&stack, &worker.id, RunKind::Work)?,
    ["run-cold-1"],
    "no retry follows an archived child"
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  Ok(())
}

/// A failed earlier run's report replay is idempotent, and a later successful run still owns the review follow-up.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_failed_earlier_run_without_archiving_worker() -> anyhow::Result<()> {
  //   test_recovery_replays_an_earlier_failed_run_without_archiving_a_node_a_later_run_finished.
  let stack = Stack::start("exit 0").await?;
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(Path::new(REPO))))
    .await?;
  stack.queue_run(&worker.id, "run-a", RunKind::Work).await?;
  stack.finish(&worker.id, "run-a", RunOutcomeKind::Failed).await?;
  stack.queue_run(&worker.id, "run-b", RunKind::Work).await?;
  stack.finish(&worker.id, "run-b", RunOutcomeKind::Success).await?;

  stack.boot().await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(
    reports.iter().map(|report| report["outcome"].as_str()).collect::<Vec<_>>(),
    [Some("failed")]
  );
  assert_eq!(reports[0]["result_refs"], json!(["run:run-a"]));
  assert_eq!(stack.store().task_state(&worker.id)?, "open");
  assert_eq!(closes_of(&stack, &worker.id)?, 0);
  settle_manager(&stack, &manager.id).await?;
  Ok(())
}

/// One pending trigger of `session_id`, created at `created_at` and due at `fire_at`.
fn write_pending_trigger(
  stack: &Stack,
  session_id: &str,
  label: &str,
  created_at: &str,
  fire_at: &str,
) -> anyhow::Result<PendingTrigger> {
  let trigger = PendingTrigger {
    delegate: None,
    delegate_claimed_at: None,
    id: trigger_files::fresh_uuid(),
    session_id: session_id.to_string(),
    fire_at: UtcDateTime::parse(fire_at)?,
    message: label.to_string(),
    created_at: UtcDateTime::parse(created_at)?,
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&stack.store().session_dir(session_id), &trigger)?;
  Ok(trigger)
}

/// Mark `trigger` fired, as its wake does, so a pause that reads pending triggers no longer holds.
fn fire_trigger(stack: &Stack, session_id: &str, trigger: &PendingTrigger) -> anyhow::Result<()> {
  let fired = PendingTrigger {
    delegate: None,
    delegate_claimed_at: None,
    status: TriggerStatus::Fired,
    fired_at: Some(UtcDateTime::now()),
    ..trigger.clone()
  };
  trigger_files::write_trigger(&stack.store().session_dir(session_id), &fired)
}

/// A review of `work_run_id` registered as started at `started_at`: it has not ended, and no process is launched yet.
async fn started_review_of(
  stack: &Stack,
  session_id: &str,
  review_id: &str,
  work_run_id: &str,
  started_at: &str,
) -> anyhow::Result<RunRecord> {
  let record = RunRecord {
    review_of_run_id: Some(work_run_id.to_string()),
    started_at: Some(UtcDateTime::parse(started_at)?),
    ..queued_run(session_id, review_id, RunKind::Review)
  };
  stack.register(record).await
}

/// A review of a work run that ended on a pending trigger: its delivery pauses and sends the parent nothing. Its
/// work run is an unlanded success, so the delivery would otherwise report it.
async fn unlanded_work_with_paused_review(
  repo: &SyntheticRepo,
  stack: &Stack,
  worker_id: &str,
) -> anyhow::Result<PendingTrigger> {
  let (branch, worktree) = worktree(repo, stack, worker_id, "run-work")?;
  let commit = Command::new("git")
    .arg("-C")
    .arg(&worktree)
    .args(["commit", "--allow-empty", "-m", "unlanded synthetic change"])
    .output()?;
  anyhow::ensure!(commit.status.success(), "the synthetic worktree commit succeeds");
  finished_work_run(stack, worker_id, "run-work", repo, &branch, &worktree, None).await?;
  started_review_of(stack, worker_id, "review-paused", "run-work", "2026-12-17T13:30:00Z").await?;
  let trigger = write_pending_trigger(
    stack,
    worker_id,
    "ci gate",
    "2026-12-17T13:30:01Z",
    "2099-01-01T00:00:00Z",
  )?;
  stack.finish(worker_id, "review-paused", RunOutcomeKind::Success).await?;
  Ok(trigger)
}

/// The incident of release 6fd278ee37: a review paused on a trigger, and a later review of the same work run starts on
/// that trigger's input. While the later review is live, a restart sends the parent nothing for the paused review. The
/// later review's own end reports once, and a second restart adds nothing.
#[tokio::test]
#[ignore = "integration"]
async fn restart_while_a_later_review_is_live_reports_only_the_later_review() -> anyhow::Result<()>
{
  let guard = ProcessGroupGuard::new();
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let trigger = unlanded_work_with_paused_review(&repo, &stack, &worker.id).await?;
  assert!(
    child_reports(&stack, &manager.id)?.is_empty(),
    "the paused review's live end sends nothing"
  );

  fire_trigger(&stack, &worker.id, &trigger)?;
  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "ci gate fired", "user", json!({}))
    .await?;
  // The live review registers unstarted, and its launch stamps the start time. A fixed past start would read the launched
  // process as dead on a host that booted after it, and the restart would then drain the review.
  let live_review = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    ..queued_run(&worker.id, "review-live", RunKind::Review)
  };
  stack.register(live_review).await?;
  let claimed = stack.claim(&worker.id, "review-live").await?;
  anyhow::ensure!(!claimed.is_empty(), "the later review claims the trigger's input");
  let live_dir = stack.store().run_dir(&worker.id, "review-live");
  std::fs::create_dir_all(&live_dir)?;
  let assistant = json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "reviewed"}]}});
  std::fs::write(live_dir.join(RAW_LOG_NAME), format!("{assistant}\n"))?;
  let mut live = Command::new("/bin/sleep").arg("30").process_group(0).spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "review-live", live.id(), &pid_start).await?;

  for _ in 0..2 {
    stack.node_pass(&worker.id).await?;
    assert!(
      child_reports(&stack, &manager.id)?.is_empty(),
      "a restart while the later review is live replays nothing for the paused review"
    );
  }

  let mut raw = std::fs::read_to_string(live_dir.join(RAW_LOG_NAME))?;
  raw.push_str("{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"reviewed\"}\n");
  std::fs::write(live_dir.join(RAW_LOG_NAME), raw)?;
  live.kill()?;
  live.wait()?;
  assert_eq!(
    wait_for_run(&stack, &guard, &worker.id, "review-live").await?,
    RunOutcomeKind::Success
  );

  settle_until(|| Ok(!stack.adapter.run_end_open_for_test(&worker.id, "review-live"))).await?;

  for _ in 0..2 {
    stack.node_pass(&worker.id).await?;
    let reports = child_reports(&stack, &manager.id)?;
    assert_eq!(reports.len(), 1, "the later review reports once: {reports:?}");
    assert_eq!(reports[0]["outcome"], "blocked");
    assert!(reports[0]["summary"].as_str().unwrap_or_default().contains("review-live"));
  }
  Ok(())
}

/// A review paused on a trigger, then a later review of the same work run that ended interrupted while no server ran.
/// The restart replays the later review's interruption once: the paused review sends nothing, and a second restart adds
/// nothing.
#[tokio::test]
#[ignore = "integration"]
async fn restart_reports_a_later_review_ended_interrupted_once_and_not_the_paused_review()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let trigger = unlanded_work_with_paused_review(&repo, &stack, &worker.id).await?;
  fire_trigger(&stack, &worker.id, &trigger)?;
  started_review_of(&stack, &worker.id, "review-later", "run-work", "2026-12-17T13:33:54Z").await?;
  stack.record_terminal(&worker.id, "review-later", RunOutcomeKind::Interrupted).await?;

  for _ in 0..2 {
    stack.node_pass(&worker.id).await?;
    let reports = child_reports(&stack, &manager.id)?;
    assert_eq!(reports.len(), 1, "exactly one report reaches the parent: {reports:?}");
    assert_eq!(reports[0]["outcome"], "interrupted");
    assert!(reports[0]["summary"].as_str().unwrap_or_default().contains("review-later"));
  }
  Ok(())
}

/// A failed work run whose report went undelivered, and a later work run that is live. Starts hold the failed run's
/// report while the later run lives. When the later run fails, its own report reaches the parent once; the failed run's
/// report follows at the next start, once, and a further start adds nothing.
#[tokio::test]
#[ignore = "integration"]
async fn restart_holds_a_failed_work_runs_report_while_a_later_work_run_is_live()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.dispatch.set_executor(None);
  let failed = RunRecord {
    started_at: Some(UtcDateTime::parse("2026-12-17T13:00:00Z")?),
    ..queued_run(&worker.id, "run-a", RunKind::Work)
  };
  stack.register(failed).await?;
  stack.record_terminal(&worker.id, "run-a", RunOutcomeKind::Failed).await?;
  stack.register(queued_run(&worker.id, "run-b", RunKind::Work)).await?;
  let mut live = Command::new("/bin/sleep").arg("30").process_group(0).spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&worker.id, "run-b", live.id(), &pid_start).await?;
  let live_dir = stack.store().run_dir(&worker.id, "run-b");
  std::fs::create_dir_all(&live_dir)?;
  let assistant = json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}});
  std::fs::write(live_dir.join(RAW_LOG_NAME), format!("{assistant}\n"))?;

  for _ in 0..2 {
    stack.boot().await?;
    assert!(
      child_reports(&stack, &manager.id)?.is_empty(),
      "a start while the later run is live reports nothing"
    );
  }

  live.kill()?;
  live.wait()?;
  stack.finish_with_error(&worker.id, "run-b", "the second attempt failed").await?;
  let run_b_reports = |reports: &[Value]| {
    reports.iter().filter(|report| report["result_refs"] == json!(["run:run-b"])).count()
  };
  stack.boot().await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(
    run_b_reports(&reports),
    1,
    "the later run's outcome reaches the parent once: {reports:?}"
  );
  assert_eq!(
    reports.len(),
    1,
    "the later run's report supersedes the failed run's held report: {reports:?}"
  );
  for _ in 0..2 {
    stack.boot().await?;
    assert_eq!(child_reports(&stack, &manager.id)?.len(), 1, "a further start adds no report");
  }
  Ok(())
}

/// A failed review whose report went undelivered, and a later review of the same work run held for low disk. Starts hold
/// the failed review's report while the held review waits. The held review ends interrupted, which supersedes the failed
/// review: the parent gets exactly one report, the later review's, and a further start adds nothing.
#[tokio::test]
#[ignore = "integration"]
async fn restart_holds_a_failed_review_while_a_later_review_is_held_then_reports_the_later_review_once()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  // The work run the reviews name. It is stopped before it starts, so it has no outcome for a replay to report.
  stack.register(queued_run(&worker.id, "run-work", RunKind::Work)).await?;
  stack
    .store()
    .request_stop(&worker.id, "run-work", "the work run never starts in this fixture")
    .await?;
  let failed = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    started_at: Some(UtcDateTime::parse("2026-12-17T13:30:00Z")?),
    ..queued_run(&worker.id, "review-failed", RunKind::Review)
  };
  stack.register(failed).await?;
  stack.record_terminal(&worker.id, "review-failed", RunOutcomeKind::Failed).await?;
  let held = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    held_since: Some(UtcDateTime::now()),
    ..queued_run(&worker.id, "review-held", RunKind::Review)
  };
  stack.register(held).await?;

  for _ in 0..2 {
    stack.boot().await?;
    assert!(
      child_reports(&stack, &manager.id)?.is_empty(),
      "a start while the held review waits reports nothing"
    );
  }

  stack.record_terminal(&worker.id, "review-held", RunOutcomeKind::Interrupted).await?;
  for _ in 0..2 {
    stack.boot().await?;
    let reports = child_reports(&stack, &manager.id)?;
    assert_eq!(reports.len(), 1, "exactly one report reaches the parent: {reports:?}");
    assert_eq!(reports[0]["outcome"], "interrupted");
    assert!(reports[0]["summary"].as_str().unwrap_or_default().contains("review-held"));
  }
  Ok(())
}

/// A failed review that a restart replays, after a later review of the same work run failed and reported under its own
/// id. The later review already holds the task's report, so the replay of the earlier review sends no second one.
#[tokio::test]
#[ignore = "integration"]
async fn restart_after_a_later_review_reported_its_failure_sends_no_second_report()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let work = RunRecord {
    started_at: Some(UtcDateTime::parse("2026-12-17T13:00:00Z")?),
    ..queued_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register(work).await?;
  stack.record_terminal(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  // No backend can review the work run, so each review's end reports `blocked` instead of launching a review.
  stack.pool.record_member_failure(
    &*stack.features.config.get()?,
    "fake",
    event_types::QUOTA_REASON_QUOTA_ERROR,
    "synthetic quota error",
    None,
  )?;
  // The reviews take the attempt ids that the review spawner gives the work run's first and second attempts.
  let earlier_id = control_events::stable_run_id(&worker.id, "review:run-work:1");
  let later_id = control_events::stable_run_id(&worker.id, "review:run-work:2");
  for (review_id, started) in
    [(&earlier_id, "2026-12-17T13:30:00Z"), (&later_id, "2026-12-17T13:40:00Z")]
  {
    let review = RunRecord {
      backend: Some("fake".to_string()),
      model: Some("fake-model".to_string()),
      review_of_run_id: Some("run-work".to_string()),
      work_commits: Some(0),
      started_at: Some(UtcDateTime::parse(started)?),
      ..queued_run(&worker.id, review_id, RunKind::Review)
    };
    stack.register(review).await?;
    stack.record_terminal(&worker.id, review_id, RunOutcomeKind::Failed).await?;
  }
  // The later review's own failure report, sourced by its own end as the live review path sends it.
  let source = stack
    .store()
    .load_all_facts(&worker.id)?
    .into_iter()
    .rev()
    .find(|event| {
      event["type"].as_str() == Some(event_types::RUN_FINISHED)
        && event["run_id"].as_str() == Some(later_id.as_str())
    })
    .context("the later review's end is recorded")?;
  {
    let guard = stack.store().control_lock().await;
    stack
      .dispatch
      .deliver_child_report_locked(
        &guard,
        &worker.id,
        source,
        "failed",
        "review failed",
        Some(&[format!("review:{later_id}")]),
        Some(&manager.id),
      )
      .await?;
  }
  assert_eq!(child_reports(&stack, &manager.id)?.len(), 1, "the later review's report is recorded");

  let before = stack.store().history_work();
  replay_pass(&stack, &worker.id, &mut PassCounters::default()).await?;
  assert_eq!(stack.store().history_work().owned_event_clones, before.owned_event_clones);

  stack.boot().await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "the replayed earlier review adds no second report: {reports:?}");
  stack.boot().await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "a second restart adds no report either: {reports:?}");
  Ok(())
}

/// A failed work run whose report went undelivered, and a queued later run that is stopped before it starts. While the
/// later run waits to start, a start holds the failed run's report. The stop makes the later run unable to start, and
/// the failed run's report then reaches the parent once, also across a restart.
#[tokio::test]
#[ignore = "integration"]
async fn restart_releases_a_failed_work_runs_report_once_its_later_run_can_never_start()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.dispatch.set_executor(None);
  let failed = RunRecord {
    started_at: Some(UtcDateTime::parse("2026-12-17T13:00:00Z")?),
    ..queued_run(&worker.id, "run-a", RunKind::Work)
  };
  stack.register(failed).await?;
  stack.record_terminal(&worker.id, "run-a", RunOutcomeKind::Failed).await?;
  stack.register(queued_run(&worker.id, "run-b", RunKind::Work)).await?;

  stack.boot().await?;
  assert!(
    child_reports(&stack, &manager.id)?.is_empty(),
    "the queued later run holds the failed run's report"
  );
  stack.store().request_stop(&worker.id, "run-b", "the operator stopped the queued run").await?;
  for _ in 0..2 {
    stack.boot().await?;
    let reports = child_reports(&stack, &manager.id)?;
    assert_eq!(reports.len(), 1, "the failed run's report reaches the parent once: {reports:?}");
    assert_eq!(reports[0]["result_refs"], json!(["run:run-a"]));
  }
  Ok(())
}

/// A run whose backend is gone closes failed at the boot that resumes it, while `later` waits to start behind it. That
/// boot sends the parent nothing: the later run owns the task's next report.
async fn hold_refused_run(
  stack: &Stack,
  manager_id: &str,
  worker_id: &str,
  later: RunRecord,
) -> anyhow::Result<()> {
  refused_run(stack, worker_id, "run-a", RunKind::Work).await?;
  stack.launch(worker_id, "run-a", DEAD_PID, DEAD_PID_START).await?;
  stack.register_with_task_spec(later, "synthetic script run").await?;
  stack.boot().await?;
  assert_eq!(stack.wait_terminal(worker_id, "run-a").await?, RunOutcomeKind::Failed);
  assert!(child_reports(stack, manager_id)?.is_empty(), "the start holds the refused run's report");
  Ok(())
}

/// A drained run that failed while a later run of its task waits to start sends the parent nothing at the drain. The
/// drain records the failure, and the later run's end owns the task's next report.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_failed_run_holds_its_report_while_a_later_run_waits() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  stack.dispatch.set_executor(None);
  ending_run(&stack, &worker_id, "run-a", Vec::new()).await?;
  stack.launch(&worker_id, "run-a", DEAD_PID, DEAD_PID_START).await?;
  stage_raw_429(&stack.store().run_dir(&worker_id, "run-a"), Duration::from_secs(3600))?;
  ending_run(&stack, &worker_id, "run-b", Vec::new()).await?;

  stack.node_pass(&worker_id).await?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-a").await?, RunOutcomeKind::Failed);
  assert!(
    child_reports(&stack, &manager_id)?.is_empty(),
    "the drain holds the failed run's report"
  );
  Ok(())
}

/// A drained run that declared a blocker while a later run of its task waits to start sends the parent nothing at the
/// drain. The later run's own end is the task's one report, and the held blocker is not sent after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_blocker_holds_its_report_while_a_later_run_waits() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id) =
    ending_worker(false, vec![result_script("later run")]).await?;
  stack.dispatch.set_executor(None);
  ending_run(&stack, &worker_id, "run-a", Vec::new()).await?;
  stack.launch(&worker_id, "run-a", DEAD_PID, DEAD_PID_START).await?;
  let run_dir = stack.store().run_dir(&worker_id, "run-a");
  stage_raw_result(&run_dir, Duration::from_secs(3600))?;
  std::fs::write(
    run_dir.join(charliebot_store::run_conclusion::REPORT_FILE_NAME),
    "BLOCKED: the API key is missing\n",
  )?;
  ending_run(&stack, &worker_id, "run-b", Vec::new()).await?;

  stack.node_pass(&worker_id).await?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-a").await?, RunOutcomeKind::Success);
  assert!(child_reports(&stack, &manager_id)?.is_empty(), "the drain holds the declared blocker");

  stack.adapter.launch(&worker_id, "run-b")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// A review that a boot drains as a success, whose verdict does not land its work, while a queued later review waits:
/// the drain sends the parent nothing. The later review's own end is the task's one report.
#[tokio::test]
#[ignore = "integration"]
async fn a_drained_review_holds_its_blocked_report_while_a_later_review_waits() -> anyhow::Result<()>
{
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  let commit = Command::new("git")
    .arg("-C")
    .arg(&worktree)
    .args(["commit", "--allow-empty", "-m", "unlanded synthetic change"])
    .output()?;
  anyhow::ensure!(commit.status.success(), "the synthetic worktree commit succeeds");
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  started_review_of(&stack, &worker.id, "review-a", "run-work", "2026-12-17T13:30:00Z").await?;
  let later = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    ..queued_run(&worker.id, "review-b", RunKind::Review)
  };
  stack.register(later).await?;
  stack.launch(&worker.id, "review-a", DEAD_PID, DEAD_PID_START).await?;
  stage_raw_verdict(
    &stack.store().run_dir(&worker.id, "review-a"),
    "changes requested: the diff misses a test",
  )?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "review-a").await?, RunOutcomeKind::Success);
  assert!(
    child_reports(&stack, &manager.id)?.is_empty(),
    "the drain holds the review's blocked report"
  );
  Ok(())
}

/// A run whose backend is gone, resumed at a boot while a queued later run waits, sends the parent nothing at the boot.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_start_holds_its_report_while_a_later_run_waits() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  stack.dispatch.set_executor(None);
  hold_refused_run(&stack, &manager_id, &worker_id, backed_work_run(&worker_id, "run-b")).await?;
  stack.boot().await?;
  assert!(child_reports(&stack, &manager_id)?.is_empty(), "a second start still holds the report");
  Ok(())
}

/// A worker task on a server that is not ready yet, which the boot pass starts before readiness; `ending_worker` starts
/// its runs once ready.
async fn ending_worker_before_ready(
  scripts: Vec<String>,
) -> anyhow::Result<(Stack, String, String)> {
  let scripts = Scripts::new(scripts);
  let options = ["fake", "fake2"]
    .map(|id| BackendOption {
      billing: Some(PoolBilling::Subscription),
      ..scripts.option(id, BACKEND_TYPE)
    })
    .to_vec();
  let route = vec!["fake".to_string(), "fake2".to_string()];
  let stack =
    Stack::start_on_home_before_ready(Arc::new(tempfile::tempdir()?), options, route).await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  Ok((stack, manager.id, worker.id))
}

/// A queued run whose backend is gone, launched by the boot pass, sends the parent nothing at the boot while a later
/// queued run waits. The later run's end is the task's one report, and a restart after it adds none.
#[tokio::test]
#[ignore = "integration"]
async fn a_boot_launch_refusal_holds_its_report_while_a_later_run_waits() -> anyhow::Result<()> {
  let (stack, manager_id, worker_id) =
    ending_worker_before_ready(vec![result_script("later run")]).await?;
  stack
    .dispatch
    .admit_input(&worker_id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  refused_run(&stack, &worker_id, "run-a", RunKind::Work).await?;
  stack.claim(&worker_id, "run-a").await?;
  stack
    .register_with_task_spec(backed_work_run(&worker_id, "run-b"), "synthetic script run")
    .await?;

  stack.boot().await?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-a").await?, RunOutcomeKind::Failed);
  // run-a's refusal decides its report while run-b is queued. The dispatch after run-a's end then starts run-b, so
  // run-b's end is the one report, whether or not the boot has returned by then.
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// A refused launch after readiness holds its report too: a launch refusal is a recovered end whenever it lands. While a
/// later queued run waits, the failure is held, and the later run's end is the task's one report.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_launch_after_readiness_holds_its_report_while_a_later_run_waits()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) =
    ending_worker(false, vec![result_script("later run")]).await?;
  stack.dispatch.set_executor(None);
  refused_run(&stack, &worker_id, "run-a", RunKind::Work).await?;
  stack
    .register_with_task_spec(backed_work_run(&worker_id, "run-b"), "synthetic script run")
    .await?;
  stack.adapter.launch(&worker_id, "run-a")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-a").await?, RunOutcomeKind::Failed);
  assert!(
    child_reports(&stack, &manager_id)?.is_empty(),
    "the live refusal holds its report while run-b waits"
  );
  stack.adapter.launch(&worker_id, "run-b")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// A queued run that the boot pass defers, because its node holds a live run until readiness, is refused by the drain
/// that launches it after readiness. The refusal holds its report while a later queued run waits.
#[tokio::test]
#[ignore = "integration"]
async fn a_refusal_the_boot_defers_and_the_drain_launches_holds_its_report_while_a_later_run_waits()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let (stack, manager_id, worker_id) =
    ending_worker_before_ready(vec![result_script("later run")]).await?;
  stack
    .register_with_task_spec(backed_work_run(&worker_id, "run-live"), "synthetic script run")
    .await?;
  let live = Command::new("/bin/sleep").arg("30").process_group(0).spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&worker_id, "run-live", live.id(), &pid_start).await?;
  refused_run(&stack, &worker_id, "run-a", RunKind::Work).await?;
  stack
    .register_with_task_spec(backed_work_run(&worker_id, "run-b"), "synthetic script run")
    .await?;

  stack.boot().await?;
  let deferred = stack.store().read_run_sync(&worker_id, "run-a")?.context("run-a is recorded")?;
  assert!(deferred.pid.is_none(), "the boot pass defers the launch of run-a until readiness");
  stack.features.services.startup_stop.mark_ready();
  stack.record_terminal(&worker_id, "run-live", RunOutcomeKind::Success).await?;
  // The post-readiness drain dispatches each deferred session; this is its dispatch of the session.
  stack.dispatch.dispatch_pending(&worker_id).await?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-a").await?, RunOutcomeKind::Failed);
  // The refusal decided its report while run-b was queued; the dispatch after run-a's end starts run-b, and run-b's end
  // is the one report.
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// The later run's success ends the task: its parent hears one report, and the held failure is not sent after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_later_run_that_succeeds_reports_once_and_the_held_failure_follows_nothing()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) =
    ending_worker(false, vec![result_script("later run")]).await?;
  stack.dispatch.set_executor(None);
  hold_refused_run(&stack, &manager_id, &worker_id, backed_work_run(&worker_id, "run-b")).await?;
  stack.adapter.launch(&worker_id, "run-b")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Success);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// The later run's failure is the task's one report: the held failure is not sent after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_later_run_that_fails_reports_once_and_the_held_failure_follows_nothing()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) =
    ending_worker(false, vec![events_script(&[result_429()], 1)]).await?;
  stack.dispatch.set_executor(None);
  hold_refused_run(&stack, &manager_id, &worker_id, backed_work_run(&worker_id, "run-b")).await?;
  stack.adapter.launch(&worker_id, "run-b")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// A later run cancelled before it started is the task's end: its parent hears one report, and the held failure is not
/// sent after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_later_run_cancelled_before_start_reports_once_and_the_held_failure_follows_nothing()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  stack.dispatch.set_executor(None);
  hold_refused_run(&stack, &manager_id, &worker_id, backed_work_run(&worker_id, "run-b")).await?;
  stack.store().request_stop(&worker_id, "run-b", "the operator cancelled the queued run").await?;
  // The launch of the queued run sees its stop request and settles the run without a process.
  stack.adapter.launch(&worker_id, "run-b")?;
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// A later run refused at its own start ends the task: its parent hears one report, and the held failure is not sent
/// after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_later_run_refused_at_its_start_reports_once_and_the_held_failure_follows_nothing()
-> anyhow::Result<()> {
  let (stack, manager_id, worker_id) = ending_worker(false, vec![result_script("unused")]).await?;
  stack.dispatch.set_executor(None);
  // A later run that records no backend is refused at its launch, as the live launch resolves its backend: the refusal
  // lands on the run as its failure.
  let unbacked =
    RunRecord { backend: None, model: None, ..synthetic_run(&worker_id, "run-b", RunKind::Work) };
  hold_refused_run(&stack, &manager_id, &worker_id, unbacked).await?;
  stack.adapter.launch(&worker_id, "run-b")?;
  assert_eq!(stack.wait_terminal(&worker_id, "run-b").await?, RunOutcomeKind::Failed);
  settle_until(|| Ok(!child_reports(&stack, &manager_id)?.is_empty())).await?;
  assert_one_report_with_no_restart(&stack, &manager_id).await
}

/// The parent holds exactly one report, and a restart after that adds none.
async fn assert_one_report_with_no_restart(stack: &Stack, manager_id: &str) -> anyhow::Result<()> {
  let reports = child_reports(stack, manager_id)?;
  assert_eq!(reports.len(), 1, "one end, one report without a restart: {reports:?}");
  assert_ne!(
    reports[0]["result_refs"],
    json!(["run:run-a"]),
    "the held failure is not sent: {reports:?}"
  );
  stack.boot().await?;
  assert_eq!(
    child_reports(stack, manager_id)?.len(),
    1,
    "a restart after the later run's report adds none"
  );
  Ok(())
}

/// A worker run that ended on a pending trigger of the worker's own sends the manager nothing, at its live end and when
/// a restart replays it: the manager holds no input from the worker and starts no turn.
#[tokio::test]
#[ignore = "integration"]
async fn run_ending_with_a_pending_trigger_sends_the_manager_nothing_across_a_restart()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker =
    stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-a", RunKind::Work).await?;
  write_pending_trigger(
    &stack,
    &worker.id,
    "ci gate",
    &UtcDateTime::now().to_str(),
    "2099-01-01T00:00:00Z",
  )?;

  stack.finish(&worker.id, "run-a", RunOutcomeKind::Success).await?;
  for restarted in [false, true] {
    if restarted {
      stack.boot().await?;
    }
    assert_eq!(stack.store().task_state(&worker.id)?, "open");
    let inputs = [event_types::AGENT_MESSAGE, event_types::CHILD_REPORT];
    let received = stack.run_event_values(&manager.id)?;
    assert!(
      !received.iter().any(|event| inputs.iter().any(|input| event["type"] == *input)),
      "{received:?}"
    );
    assert!(stack.run_records(&manager.id)?.is_empty(), "the pause starts no turn of the manager");
  }
  Ok(())
}

/// The run-error notices that `parent_id` holds for one run of `session_id`.
fn run_error_notices(
  stack: &Stack,
  parent_id: &str,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<Vec<Value>> {
  let notice_id = control_events::stable_run_error_notice_id(session_id, run_id);
  Ok(
    stack
      .run_event_values(parent_id)?
      .into_iter()
      .filter(|event| {
        event["type"] == event_types::AGENT_MESSAGE
          && event["id"].as_str() == Some(notice_id.as_str())
      })
      .collect(),
  )
}

/// Admit one user message to `manager_id`, dispatch it, and wait until the manager's runs have ended. The dispatch
/// schedules the turn on its own task and returns before the turn ends, so the wait is what makes the turn's facts
/// readable. Returns the run that the dispatch launched.
async fn launch_manager_turn(stack: &Stack, manager_id: &str) -> anyhow::Result<String> {
  stack
    .dispatch
    .admit_input(manager_id, event_types::USER, "Start the synthetic turn.", "user", json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(manager_id).await?;
  let run_id =
    decision["run_id"].as_str().context("the manager's turn launched a run")?.to_string();
  settle_manager(stack, manager_id).await?;
  Ok(run_id)
}

/// A child manager whose turn ends with a non-quota error sends its parent one notice, with the error text and the run
/// id. The parent's own turn then runs on the same script and ends in its own error.
#[tokio::test]
#[ignore = "integration"]
async fn child_manager_run_error_notifies_the_parent_once() -> anyhow::Result<()> {
  let stack = Stack::start("printf 'synthetic turn failure\\n' >&2; exit 1").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;

  let run_id = launch_manager_turn(&stack, &child.id).await?;
  settle_manager(&stack, &parent.id).await?;
  let notices = run_error_notices(&stack, &parent.id, &child.id, &run_id)?;
  assert_eq!(notices.len(), 1, "{notices:?}");
  let content = notices[0]["content"].as_str().context("the notice carries its text")?;
  assert!(content.contains("synthetic turn failure"), "{content}");
  assert!(content.contains(&run_id), "{content}");
  let run =
    stack.store().read_run_sync(&child.id, &run_id)?.context("the child's turn is recorded")?;
  assert_eq!(run.error.as_deref(), Some("synthetic turn failure"), "{run:?}");
  Ok(())
}

/// A root manager's turn error keeps the display it has today: an Agent error on its own session, and no notice.
#[tokio::test]
#[ignore = "integration"]
async fn root_manager_run_error_sends_no_run_error_notice() -> anyhow::Result<()> {
  let stack = Stack::start("printf 'synthetic turn failure\\n' >&2; exit 1").await?;
  stack.write_access_key()?;
  let root = stack.node("root", None, TaskProfile::Manager, None).await?;

  launch_manager_turn(&stack, &root.id).await?;
  let events = stack.run_event_values(&root.id)?;
  assert!(
    events.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR
      && event["content"].as_str() == Some("Agent error: synthetic turn failure")),
    "{events:?}"
  );
  assert!(!events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE), "{events:?}");
  Ok(())
}

/// A restart replays a child manager's errored run through the manager branch of the boot pass. The notice that the
/// live end sent keeps its stable id and stays one, and the replay launches no run of its own.
#[tokio::test]
#[ignore = "integration"]
async fn restart_replay_sends_no_run_error_notice() -> anyhow::Result<()> {
  let stack = Stack::start("printf 'synthetic turn failure\\n' >&2; exit 1").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child = stack.node("child", Some(&parent.id), TaskProfile::Manager, None).await?;
  let run_id = launch_manager_turn(&stack, &child.id).await?;
  settle_manager(&stack, &parent.id).await?;
  assert_eq!(run_error_notices(&stack, &parent.id, &child.id, &run_id)?.len(), 1);

  let counters = stack.boot().await?;
  assert_eq!(run_error_notices(&stack, &parent.id, &child.id, &run_id)?.len(), 1);
  assert_eq!(stack.run_records(&child.id)?.len(), 1, "the replay launches no run of its own");
  assert_eq!(counters.followups, 2, "{counters:?}");
  Ok(())
}

/// A backend id that `backends.options` and `backends.pools` do not list.
const UNLISTED_BACKEND: &str = "unlisted-backend";

/// Run a manager turn through the queue with no backend option. The queue resolves the session's backend and refuses the
/// turn when it cannot: an unlisted id, or the pool with no member recorded.
async fn refuse_manager_turn(
  stack: &Stack,
  manager: &SessionMetadata,
  run_id: &str,
) -> anyhow::Result<()> {
  stack.queue_run(&manager.id, run_id, RunKind::ManagerTurn).await?;
  let transport_dir = stack.home.path().join("runs").join(run_id);
  std::fs::create_dir_all(&transport_dir)?;
  let on_task_spawn: TaskSpawnCallback = Arc::new(|_pid, _start| Box::pin(async { Ok(()) }));
  let on_task_finish: TaskFinishCallback =
    Arc::new(|_native_id, _exit_code, _extras, _done_event, _run_error| {
      Box::pin(async { Ok(false) })
    });
  let queue = Arc::clone(&stack.tasks.queue);
  let callbacks = queue.session_callbacks(
    Arc::clone(&stack.features),
    Arc::clone(&stack.completion),
    Arc::new(|_| Ok((false, String::new()))),
  );
  queue
    .run_message(MasterTurnRequest {
      cfg: Arc::clone(&stack.cfg),
      session_meta: manager.clone(),
      user_content: "Start the refused turn.".to_string(),
      callbacks,
      user_event_ids: Vec::new(),
      task_instructions: String::new(),
      task_run: TaskRunBinding {
        session_id: manager.id.clone(),
        run_id: run_id.to_string(),
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish,
      backend_option: None,
      extra_claude_flags: None,
      uploaded_files: None,
      extra_env: None,
    })
    .await?;
  Ok(())
}

/// The refusal text a session shows: the content of its one Agent error.
fn shown_refusal(events: &[Value]) -> anyhow::Result<String> {
  let errors = events
    .iter()
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .map(|event| {
      event["content"].as_str().map(str::to_string).context("the error carries its text")
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
  anyhow::ensure!(errors.len() == 1, "one refusal shows one Agent error: {errors:?}");
  let shown = errors[0].strip_prefix("Agent error: ").context("the error is an Agent error")?;
  Ok(shown.to_string())
}

/// A child manager whose pinned backend id `backends.options` does not list. The queue refuses its turn, and the parent
/// gets one notice with the refusal text the child shows and the run id.
#[tokio::test]
#[ignore = "integration"]
async fn child_manager_refusal_notifies_the_parent_once() -> anyhow::Result<()> {
  let stack = Stack::start("printf 'synthetic turn failure\\n' >&2; exit 1").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child =
    stack.node_on("child", Some(&parent.id), TaskProfile::Manager, None, UNLISTED_BACKEND).await?;
  let run_id = "refused-child-run";

  refuse_manager_turn(&stack, &child, run_id).await?;
  let refusal = shown_refusal(&stack.run_event_values(&child.id)?)?;
  assert!(
    refusal.contains("backend 'unlisted-backend' is not a backends.options or backends.pools id"),
    "{refusal}"
  );
  settle_manager(&stack, &parent.id).await?;
  let notices = run_error_notices(&stack, &parent.id, &child.id, run_id)?;
  assert_eq!(notices.len(), 1, "{notices:?}");
  let content = notices[0]["content"].as_str().context("the notice carries its text")?;
  assert!(content.contains(&refusal), "{content}");
  assert!(content.contains(run_id), "{content}");
  Ok(())
}

/// A root manager's refusal keeps today's display: an Agent error on its own session and no notice, since a root has no
/// parent to tell.
#[tokio::test]
#[ignore = "integration"]
async fn root_manager_refusal_sends_no_notice() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.write_access_key()?;
  let root = stack.node_on("root", None, TaskProfile::Manager, None, DECLARED_POOL_ID).await?;

  refuse_manager_turn(&stack, &root, "refused-root-run").await?;
  let events = stack.run_event_values(&root.id)?;
  shown_refusal(&events)?;
  assert!(!events.iter().any(|event| event["type"] == event_types::AGENT_MESSAGE), "{events:?}");
  Ok(())
}

/// A restart replays a refused child run through the boot pass's manager branch. The notice keeps its stable id and stays
/// one, and the replay launches no run of its own.
#[tokio::test]
#[ignore = "integration"]
async fn restart_replay_of_a_refused_child_run_keeps_one_notice() -> anyhow::Result<()> {
  let stack = Stack::start("printf 'synthetic turn failure\\n' >&2; exit 1").await?;
  stack.write_access_key()?;
  let parent = stack.node("parent", None, TaskProfile::Manager, None).await?;
  let child =
    stack.node_on("child", Some(&parent.id), TaskProfile::Manager, None, DECLARED_POOL_ID).await?;
  let run_id = "refused-child-run";
  refuse_manager_turn(&stack, &child, run_id).await?;
  stack.record_terminal(&child.id, run_id, RunOutcomeKind::Failed).await?;
  settle_manager(&stack, &parent.id).await?;
  assert_eq!(run_error_notices(&stack, &parent.id, &child.id, run_id)?.len(), 1);

  stack.boot().await?;
  assert_eq!(run_error_notices(&stack, &parent.id, &child.id, run_id)?.len(), 1);
  assert_eq!(stack.run_records(&child.id)?.len(), 1, "the replay launches no run of its own");
  Ok(())
}

/// An existing parent report is not delivered or dispatched again, and recovery archives the worker exactly once.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_archives_worker_after_deduplicating_its_existing_failure_report()
-> anyhow::Result<()> {
  //   test_recovery_archives_an_open_worker_whose_failure_report_the_parent_already_holds.
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-failed", RunKind::Work).await?;
  stack.record_terminal(&worker.id, "run-failed", RunOutcomeKind::Failed).await?;
  let source = stack
    .run_events(&worker.id)?
    .into_iter()
    .rev()
    .find(|event| {
      event["type"].as_str() == Some(event_types::RUN_FINISHED)
        && event["run_id"].as_str() == Some("run-failed")
    })
    .context("the failed worker run has its terminal event")?;
  stack.dispatch.set_executor(None);
  let result_refs = vec!["run:run-failed".to_string()];
  let (_report, created) = stack
    .dispatch
    .deliver_child_report(
      &worker.id,
      source,
      "failed",
      "run run-failed failed",
      Some(&result_refs),
      Some(&manager.id),
    )
    .await?;
  assert!(created, "the setup delivery creates the parent's report");
  assert_eq!(child_reports(&stack, &manager.id)?.len(), 1);

  stack.node_pass(&worker.id).await?;
  assert_eq!(
    child_reports(&stack, &manager.id)?.len(),
    1,
    "replay does not append a second report"
  );
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  assert_eq!(closes_of(&stack, &worker.id)?, 1);

  stack.node_pass(&worker.id).await?;
  assert_eq!(
    child_reports(&stack, &manager.id)?.len(),
    1,
    "a repeated pass does not append another report"
  );
  assert_eq!(closes_of(&stack, &worker.id)?, 1, "a repeated pass does not archive twice");
  Ok(())
}

/// A work-run retry record the way its registrar writes it: the original run's fields, no fresh backend choice.
fn retry_fields() -> RetryRunFields {
  RetryRunFields {
    kind: RunKind::Work,
    backend: None,
    model: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    sequence_ref: None,
    review_of_run_id: None,
    input_event_ids: Vec::new(),
  }
}

/// A failed worker run that names the error ending it reports that error to its parent, not the run's last output.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_reports_a_failed_worker_run_with_the_error_that_ended_it() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-failed", RunKind::Work).await?;
  stack.finish_with_error(&worker.id, "run-failed", "the verdict report does not parse").await?;

  stack.node_pass(&worker.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1, "{reports:?}");
  assert_eq!(reports[0]["outcome"], "failed");
  assert_eq!(reports[0]["summary"], "the verdict report does not parse");
  Ok(())
}

/// A failed run whose operator-registered retry waits to start holds its report: the retry owns the task's next report,
/// as a later run that waits to start does. Once the operator stops the retry, it can never start, and the failed run's
/// report reaches the parent once, also across a restart.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_replays_a_failed_run_whose_retry_an_operator_registered_once_the_retry_cannot_start()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-failed", RunKind::Work).await?;
  stack.finish(&worker.id, "run-failed", RunOutcomeKind::Failed).await?;
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .create_retry_run_locked(
      &guard,
      &worker.id,
      "operator-retry",
      "run-failed",
      None,
      retry_fields(),
    )
    .await?;
  drop(guard);
  let retry = stack
    .run_records(&worker.id)?
    .into_iter()
    .find(|candidate| candidate.retry_of_run_id.as_deref() == Some("run-failed"))
    .context("the operator registered its retry")?;

  // With no executor the pass schedules no launch, so the retry stays waiting to start. A scheduled launch would race
  // the stop below and could report its own withheld start.
  stack.dispatch.set_executor(None);
  stack.node_pass(&worker.id).await?;
  assert_eq!(
    child_reports(&stack, &manager.id)?.len(),
    0,
    "the queued retry holds the failed run's report"
  );
  stack.store().request_stop(&worker.id, &retry.id, "the operator cancelled the retry").await?;
  stack.dispatch.set_executor(Some(stack.adapter.clone()));
  for _ in 0..2 {
    stack.boot().await?;
    let reports = child_reports(&stack, &manager.id)?;
    assert_eq!(reports.len(), 1, "the failed run's report reaches the parent once: {reports:?}");
    assert_eq!(reports[0]["result_refs"], json!(["run:run-failed"]));
  }
  Ok(())
}

/// A failed run whose failover registered its retry takes no second follow-up at replay: the retry owns the
/// follow-up, and the parent gets no report alongside it.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_skips_the_replay_of_a_failed_run_whose_failover_registered_its_retry()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-failed", RunKind::Work).await?;
  stack.finish(&worker.id, "run-failed", RunOutcomeKind::Failed).await?;
  // The failover requests its retry under the request id it derives, and the store stores the retry under that id's
  // stable run id: the replay matches the stored form.
  let failover_request = control_events::stable_run_id(&worker.id, "quota-failover:run-failed");
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .create_retry_run_locked(
      &guard,
      &worker.id,
      &failover_request,
      "run-failed",
      None,
      retry_fields(),
    )
    .await?;
  drop(guard);

  stack.node_pass(&worker.id).await?;
  assert_eq!(
    child_reports(&stack, &manager.id)?.len(),
    0,
    "the failover's retry owns the follow-up; the replay adds no report"
  );
  Ok(())
}

/// After a real pool failover the failed run's retry is stored under the failover's stored id, and a node pass reports
/// the failed run to no parent. The live failover already took the run's follow-up, so this pass does not reach the
/// replay's failed branch; `recovery_skips_the_replay_of_a_failed_run_whose_failover_registered_its_retry` covers it.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_after_a_real_failover_reports_nothing_for_the_failed_run() -> anyhow::Result<()>
{
  let (stack, manager_id, worker_id, run_id, _staged) =
    run_ending_entry(RunEntry::Launch, true).await?;
  assert_ending(&stack, &manager_id, &worker_id, &run_id, true).await?;
  let retry = stack
    .run_records(&worker_id)?
    .into_iter()
    .find(|candidate| candidate.retry_of_run_id.as_deref() == Some(run_id.as_str()))
    .context("the failover registered its retry")?;
  let request = control_events::stable_run_id(&worker_id, &format!("quota-failover:{run_id}"));
  assert_eq!(
    retry.id,
    control_events::stable_run_id(&worker_id, &request),
    "the retry is stored under the stored form"
  );

  stack.node_pass(&worker_id).await?;
  // The retry's own completion may report to the parent; the failed run must not be reported as failed.
  let reports = stack.child_reports(&manager_id)?;
  let reported_failure = reports.iter().any(|report| {
    report["outcome"] == "failed"
      || report["result_refs"]
        .as_array()
        .is_some_and(|refs| refs.contains(&json!(format!("run:{run_id}"))))
  });
  assert!(
    !reported_failure,
    "the failover's retry owns the follow-up; the replay reports no failure: {reports:?}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn reconcile_replays_an_already_delivered_blocked_report_without_duplication()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(implement_spec(&repo.repo)))
    .await?;
  stack.dispatch.set_executor(None);
  let (branch, worktree) = worktree(&repo, &stack, &worker.id, "run-work")?;
  let commit = Command::new("git")
    .arg("-C")
    .arg(&worktree)
    .args(["commit", "--allow-empty", "-m", "unlanded synthetic change"])
    .output()?;
  anyhow::ensure!(commit.status.success(), "the synthetic worktree commit succeeds");
  finished_work_run(&stack, &worker.id, "run-work", &repo, &branch, &worktree, None).await?;
  review_of(&stack, &worker.id, "review-replay-1", "run-work", RunOutcomeKind::Success, "fake2")
    .await?;
  review_of(&stack, &worker.id, "review-replay-2", "run-work", RunOutcomeKind::Success, "fake3")
    .await?;

  stack.node_pass(&worker.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  assert!(
    reports[0]["summary"].as_str().unwrap_or_default().contains("ended without landing work run")
  );
  let worker_facts = stack.run_events(&worker.id)?.len();
  let manager_facts = stack.run_events(&manager.id)?.len();

  stack.node_pass(&worker.id).await?;
  assert_eq!(child_reports(&stack, &manager.id)?.len(), 1);
  assert_eq!(stack.run_events(&worker.id)?.len(), worker_facts);
  assert_eq!(stack.run_events(&manager.id)?.len(), manager_facts);
  assert_eq!(stack.store().task_state(&worker.id)?, "archived");
  Ok(())
}

/// The loop child's close fact and report counts, read from the store.
fn closes(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_events(session_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
      .map(|event| event.to_value())
      .collect(),
  )
}

fn stop_requests(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<usize> {
  Ok(
    stack
      .run_events(session_id)?
      .iter()
      .filter(|event| {
        event["type"].as_str() == Some(event_types::RUN_STOP_REQUESTED)
          && event["run_id"].as_str() == Some(run_id)
      })
      .count(),
  )
}

/// Wait until every run of the manager has a terminal fact: the turns that the child reports woke have ended, so the
/// test's stack drops with no process of its own in flight.
async fn settle_manager(stack: &Stack, manager_id: &str) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let events = stack.run_events(manager_id)?;
    let mut open = false;
    for run in stack.run_records(manager_id)? {
      if run_records::terminal_outcome(&events, &run.id)?.is_none() {
        open = true;
      }
    }
    if !open {
      return Ok(());
    }
    anyhow::ensure!(Instant::now() < deadline, "the manager's turns did not settle");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

/// A manager with one loop child under it. The child's marker is the loop's durable state on disk.
async fn loop_child(stack: &Stack, marker: LoopMarker) -> anyhow::Result<(String, String)> {
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let child = stack.node("loop-child", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.write_marker(&child.id, &marker)?;
  Ok((manager.id, child.id))
}

fn close_owed(outcome: &str, summary: &str) -> Option<LoopClose> {
  Some(LoopClose {
    outcome: outcome.to_string(),
    summary: summary.to_string(),
    result_refs: vec!["loop:1".to_string()],
  })
}

fn marker(status: &str, close: Option<LoopClose>) -> LoopMarker {
  LoopMarker { status: status.to_string(), close }
}

/// One iteration of the loop: a run of the child that carries the loop's sequence reference.
async fn iteration(
  stack: &Stack,
  child_id: &str,
  manager_id: &str,
  run_id: &str,
  position: i64,
) -> anyhow::Result<RunRecord> {
  let record = RunRecord {
    kind: RunKind::Iteration,
    sequence_ref: Some(SequenceRef {
      kind: LOOP_KIND.to_string(),
      owner_ref: manager_id.to_string(),
      position,
    }),
    ..queued_work(child_id, run_id)
  };
  stack.register(record).await
}

/// One scheduled step of the probe controller: a queued run of the child that carries the probe's sequence reference.
fn probe_step(session_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    kind: RunKind::ScheduledStep,
    sequence_ref: Some(SequenceRef {
      kind: PROBE_KIND.to_string(),
      owner_ref: "cron:nightly@2026-10-08T00:00Z".to_string(),
      position: 0,
    }),
    ..queued_run(session_id, run_id, RunKind::ScheduledStep)
  }
}

/// A durable finish asks the owning controller's after-run duty. A cron step's finish re-drives its firing, and a
/// running loop's iteration leaves its child open. No owned run logs the no-controller warning.
#[tokio::test]
#[ignore = "integration"]
async fn a_finished_sequence_run_asks_its_owning_controller_after_run() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  // A running loop owes no close yet, so its close step returns and the child stays open.
  let (manager, child) = loop_child(&stack, marker("running", None)).await?;
  stack.register(probe_step(&child, "step-0")).await?;
  iteration(&stack, &child, &manager, "iter-1", 1).await?;

  stack.adapter.after_worker_run_for_test(&child, "step-0", "success").await?;
  assert_eq!(stack.probe_calls(&child)?, ["after_run step-0"]);

  let log = LogCapture::default();
  let _guard = log.install();
  stack.adapter.after_worker_run_for_test(&child, "iter-1", "success").await?;
  assert!(
    !log.text().contains("sequence_run_without_controller"),
    "an owned run logs no warning: {}",
    log.text()
  );
  assert_eq!(stack.store().task_state(&child)?, "open");
  Ok(())
}

/// Recovery replays a terminal step and an unlaunched one, one follow-up each, and leaves a launched, non-terminal step
/// to the earlier pass.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_asks_the_owning_controller_and_counts_one_follow_up() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let child = stack.node("leaf", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.register(probe_step(&child.id, "step-fin")).await?;
  stack.register(probe_step(&child.id, "step-queued")).await?;
  stack.register(probe_step(&child.id, "step-live")).await?;
  stack.record_terminal(&child.id, "step-fin", RunOutcomeKind::Success).await?;
  stack.launch(&child.id, "step-live", 999_999, "1-424000").await?;

  let mut counters = PassCounters::default();
  recovery::replay_followups(
    &stack.features,
    &stack.adapter,
    &child.id,
    &mut counters,
    || stack.features.store.list_run_records_sync(&child.id),
    None,
    None,
  )
  .await?;

  assert_eq!(counters.followups, 2);
  assert_eq!(
    stack.probe_calls(&child.id)?,
    ["recover_run step-fin success", "recover_run step-queued none"]
  );
  let events = stack.run_events(&child.id)?;
  assert!(
    run_records::terminal_outcome(&events, "step-live")?.is_none(),
    "the launched step keeps no terminal fact"
  );
  Ok(())
}

/// The owning package of an orphan Run is gone: no registered controller claims its kind, and the Run it left behind
/// outlives it.
const ORPHAN_KIND: &str = "deleted_feature";
const ORPHAN_OWNER: &str = "deleted:loop-1";

/// A queued Run whose sequence kind no registered controller claims.
fn orphan_run(session_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    kind: RunKind::Iteration,
    sequence_ref: Some(SequenceRef {
      kind: ORPHAN_KIND.to_string(),
      owner_ref: ORPHAN_OWNER.to_string(),
      position: 1,
    }),
    ..queued_run(session_id, run_id, RunKind::Iteration)
  }
}

/// Assert that the log holds exactly one `sequence_run_without_controller` warning, naming the session, the run and the
/// owner_ref.
fn assert_one_no_controller_warning(log: &LogCapture, session_id: &str, run_id: &str) {
  let logged = log.text();
  let warnings: Vec<&str> =
    logged.lines().filter(|line| line.contains("sequence_run_without_controller")).collect();
  assert_eq!(warnings.len(), 1, "one no-controller warning: {logged}");
  assert!(warnings[0].contains(session_id), "the warning names the session: {}", warnings[0]);
  assert!(
    warnings[0].contains(&format!("run_id={run_id}")),
    "the warning names the run: {}",
    warnings[0]
  );
  assert!(
    warnings[0].contains(&format!("owner_ref={ORPHAN_OWNER}")),
    "the warning names the owner: {}",
    warnings[0]
  );
}

/// A Run whose kind no controller owns logs the warning with the session, run and owner_ref, and its finish lands
/// nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_finish_without_a_controller_warns_and_does_nothing_else() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let leaf = stack.node("leaf", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.register(orphan_run(&leaf.id, "orphan")).await?;
  let log = LogCapture::default();
  let _guard = log.install();

  stack.adapter.after_worker_run_for_test(&leaf.id, "orphan", "success").await?;

  assert_one_no_controller_warning(&log, &leaf.id, "orphan");
  let stored =
    stack.store().read_run_sync(&leaf.id, "orphan")?.expect("the queued run stays registered");
  assert_eq!(stored.pid, None, "nothing started");
  assert!(
    run_records::terminal_outcome(&stack.run_events(&leaf.id)?, "orphan")?.is_none(),
    "nothing landed"
  );
  Ok(())
}

/// One replay pass over a node, returning the log lines the pass wrote.
async fn replay_pass(
  stack: &Stack,
  session_id: &str,
  counters: &mut PassCounters,
) -> anyhow::Result<LogCapture> {
  let log = LogCapture::default();
  let _guard = log.install();
  recovery::replay_followups(
    &stack.features,
    &stack.adapter,
    session_id,
    counters,
    || stack.features.store.list_run_records_sync(session_id),
    None,
    None,
  )
  .await?;
  Ok(log)
}

/// The `run_finished` facts a node holds for one run.
fn run_finished_count(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<usize> {
  Ok(
    stack
      .run_events(session_id)?
      .iter()
      .filter(|event| {
        event["type"].as_str() == Some(event_types::RUN_FINISHED)
          && event["run_id"].as_str() == Some(run_id)
      })
      .count(),
  )
}

/// Recovery of a registered, unlaunched Run whose controller is gone lands its interrupted finish once and logs the
/// warning. A second pass finds the terminal fact and only logs.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_without_a_controller_lands_interrupted_then_only_logs() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let leaf = stack.node("leaf", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.register(orphan_run(&leaf.id, "orphan")).await?;
  let mut counters = PassCounters::default();

  let first = replay_pass(&stack, &leaf.id, &mut counters).await?;

  assert_eq!(counters.followups, 0);
  assert_one_no_controller_warning(&first, &leaf.id, "orphan");
  let stored =
    stack.store().read_run_sync(&leaf.id, "orphan")?.expect("the orphan run stays registered");
  assert!(stored.ended_at.is_some(), "the interrupted finish writes the run's end");
  let events = stack.run_events(&leaf.id)?;
  assert_eq!(run_records::terminal_outcome(&events, "orphan")?, Some(RunOutcomeKind::Interrupted));
  assert_eq!(run_finished_count(&stack, &leaf.id, "orphan")?, 1);

  let second = replay_pass(&stack, &leaf.id, &mut counters).await?;

  assert_eq!(counters.followups, 0, "a terminal Run only logs");
  assert_one_no_controller_warning(&second, &leaf.id, "orphan");
  assert_eq!(
    run_finished_count(&stack, &leaf.id, "orphan")?,
    1,
    "the second pass lands nothing twice"
  );
  Ok(())
}

/// A launched, non-terminal Run without its controller is followed like any other live Run, with no interrupted finish
/// and no warning.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_follows_a_live_sequence_run_without_its_controller() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let leaf = stack.node("leaf", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.register(orphan_run(&leaf.id, "orphan")).await?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&leaf.id, "orphan", live.id(), &pid_start).await?;
  let log = LogCapture::default();
  let _log_guard = log.install();

  let counters = stack.node_pass(&leaf.id).await?;

  let key = (leaf.id.clone(), "orphan".to_string());
  assert!(
    stack.adapter.resume_follows().contains(&key),
    "the live run is followed in the background"
  );
  assert_eq!(counters.resumed, 1);
  assert_eq!(counters.followups, 0);
  assert!(
    !log.text().contains("sequence_run_without_controller"),
    "a live run logs no warning: {}",
    log.text()
  );
  assert!(run_records::terminal_outcome(&stack.run_events(&leaf.id)?, "orphan")?.is_none());
  assert!(live.try_wait()?.is_none(), "the node pass leaves the live run running");
  live.kill()?;
  live.wait()?;
  settle_until(|| Ok(!stack.adapter.resume_follows().contains(&key))).await?;
  Ok(())
}

/// A launch that reaches a controller-less sequence Run fails before any process starts. The error names the owner_ref,
/// rides the run's own events log, and lands the failed finish.
#[tokio::test]
#[ignore = "integration"]
async fn a_launch_without_a_controller_fails_loudly_naming_the_owner_ref() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let leaf = stack.node("leaf", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.register(orphan_run(&leaf.id, "orphan")).await?;

  let observation =
    SequenceExecutor::launch_and_settle(stack.adapter.as_ref(), &leaf.id, "orphan", None).await?;

  assert_eq!(observation.withheld, None);
  assert_eq!(observation.outcome.as_deref(), Some("failed"));
  let stored =
    stack.store().read_run_sync(&leaf.id, "orphan")?.expect("the orphan run stays registered");
  assert_eq!(stored.pid, None, "no process ever started");
  let events_log = stack.store().run_dir(&leaf.id, "orphan").join(run_records::RUN_EVENTS_NAME);
  let error_events = std::fs::read_to_string(&events_log)?
    .lines()
    .map(serde_json::from_str::<Value>)
    .collect::<Result<Vec<_>, _>>()?;
  assert_eq!(error_events.len(), 1, "the launch's one durable evidence: {error_events:?}");
  assert_eq!(error_events[0]["type"], event_types::ERROR);
  let message = error_events[0]["message"].as_str().unwrap_or_default();
  assert_eq!(
    message,
    format!(
      "TaskInvalidError: sequence run orphan carries owner_ref {} and no registered controller owns its kind",
      charliebot_core::text_repr::str_repr(ORPHAN_OWNER)
    ),
    "the error matches Python's class and message"
  );
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&leaf.id)?, "orphan")?,
    Some(RunOutcomeKind::Failed)
  );
  Ok(())
}

/// The registered controller marks a loop that a prior process left running as interrupted, during the boot pass.
#[tokio::test]
#[ignore = "integration"]
async fn restart_recovery_marks_a_running_loop_through_the_registered_controller()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let (_manager, child) = loop_child(&stack, marker("running", None)).await?;

  stack.boot().await?;
  assert_eq!(stack.read_marker(&child)?.status, "interrupted");
  stack.boot().await?;
  assert_eq!(stack.read_marker(&child)?.status, "interrupted", "a repeated pass marks nothing new");
  Ok(())
}

/// The close step stopped the queued iteration and closed the child. After the operator reopens it, the boot pass
/// leaves it open, adds no stop request, and writes no second close.
#[tokio::test]
#[ignore = "integration"]
async fn a_reopened_child_stays_open_across_restarts() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let (manager, child) =
    loop_child(&stack, marker("blocked", close_owed("blocked", "[Synthetic loop 1] blocked")))
      .await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.record_terminal(&child, "iter-run-1", RunOutcomeKind::Success).await?;
  iteration(&stack, &child, &manager, "iter-run-2", 2).await?;
  stack.store().request_stop(&child, "iter-run-2", "loop-close:iter-run-2").await?;
  let evidence =
    json!({"summary": "[Synthetic loop 1] blocked", "result_refs": ["loop:1"], "run_ids": []});
  SequenceCompletion::close_sequence_child(
    stack.completion.as_ref(),
    &child,
    "loop-close",
    "blocked",
    &evidence,
  )
  .await?;
  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  stack
    .completion
    .restore_task(&child, "reopen-1", "operator retry", &CallerIdentity::Operator)
    .await?;
  assert_eq!(stack.store().task_state(&child)?, "open");

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&child)?, "open");
  assert_eq!(stop_requests(&stack, &child, "iter-run-2")?, 1, "no new stop request");
  assert_eq!(closes(&stack, &child)?.len(), 1);
  settle_manager(&stack, &manager).await?;
  assert_eq!(child_reports(&stack, &manager)?.len(), 1);
  Ok(())
}

/// A launched iteration with a durable stop request ends at startup, and its after-run closes the child with the loop's
/// failed outcome.
#[tokio::test]
#[ignore = "integration"]
async fn startup_closes_a_loop_whose_stop_requested_iteration_ended() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let (manager, child) =
    loop_child(&stack, marker("running", close_owed("failed", "[Synthetic loop 1] failed")))
      .await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stage_raw_result(&stack.store().run_dir(&child, "iter-run-1"), Duration::from_secs(1))?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&child, "iter-run-1", live.id(), &pid_start).await?;
  stack.store().request_stop(&child, "iter-run-1", "boot-stop").await?;

  stack.boot().await?;

  wait_for_exit(&mut live).await?;
  let events = stack.run_events(&child)?;
  assert_eq!(
    run_records::terminal_outcome(&events, "iter-run-1")?,
    Some(RunOutcomeKind::Interrupted)
  );
  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  let closed = closes(&stack, &child)?;
  assert_eq!(closed.len(), 1);
  assert_eq!(closed[0]["sequence_outcome"], "failed");
  settle_manager(&stack, &manager).await?;
  let reports = child_reports(&stack, &manager)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "failed");
  Ok(())
}

/// Wait until a child process exits and reap it. The stop's signal lands during the boot pass, so the exit follows.
async fn wait_for_exit(child: &mut Child) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while child.try_wait()?.is_none() {
    anyhow::ensure!(Instant::now() < deadline, "the stopped process did not exit");
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  Ok(())
}

/// The loop's final state is on disk and its close is not. The boot pass closes the child with the loop's outcome and
/// delivers one final report to the parent.
#[tokio::test]
#[ignore = "integration"]
async fn startup_closes_a_loop_that_crashed_between_final_state_and_close() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let summary = "[Synthetic loop 1] Loop ran 2 iteration(s)\n\niter one report\n\niter two report";
  let (manager, child) =
    loop_child(&stack, marker("blocked", close_owed("blocked", summary))).await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.record_terminal(&child, "iter-run-1", RunOutcomeKind::Success).await?;
  iteration(&stack, &child, &manager, "iter-run-2", 2).await?;
  stack.record_terminal(&child, "iter-run-2", RunOutcomeKind::Success).await?;

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  let closed = closes(&stack, &child)?;
  assert_eq!(closed.len(), 1);
  assert_eq!(closed[0]["sequence_outcome"], "blocked");
  settle_manager(&stack, &manager).await?;
  let reports = child_reports(&stack, &manager)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  assert_eq!(reports[0]["summary"], summary);
  assert_eq!(reports[0]["result_refs"], json!(["loop:1"]));
  Ok(())
}

/// A loop whose final failed state carries its end error and whose close a crash cut. The boot pass closes the child
/// failed, and the parent's one final report carries the end error text.
#[tokio::test]
#[ignore = "integration"]
async fn startup_closes_a_failed_loop_and_reports_its_end_error() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let summary = "[Synthetic loop 1] end error: synthetic failure";
  let (manager, child) =
    loop_child(&stack, marker("failed", close_owed("failed", summary))).await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.record_terminal(&child, "iter-run-1", RunOutcomeKind::Success).await?;

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  assert_eq!(closes(&stack, &child)?[0]["sequence_outcome"], "failed");
  settle_manager(&stack, &manager).await?;
  let reports = child_reports(&stack, &manager)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "failed");
  assert!(
    reports[0]["summary"].as_str().unwrap_or_default().contains("end error: synthetic failure")
  );
  Ok(())
}

/// A queued iteration never launches. The close step stops it first, so the child closes and the queued run stays
/// unlaunched.
#[tokio::test]
#[ignore = "integration"]
async fn startup_closes_a_loop_with_an_unlaunched_iteration_stopped_first() -> anyhow::Result<()> {
  //   test_startup_closes_a_loop_that_crashed_with_an_iteration_registered_unlaunched.
  let stack = Stack::start("exit 0").await?;
  let (manager, child) =
    loop_child(&stack, marker("blocked", close_owed("blocked", "[Synthetic loop 1] blocked")))
      .await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.record_terminal(&child, "iter-run-1", RunOutcomeKind::Success).await?;
  iteration(&stack, &child, &manager, "iter-run-2", 2).await?;

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  assert_eq!(closes(&stack, &child)?.len(), 1);
  let queued =
    stack.store().read_run_sync(&child, "iter-run-2")?.expect("the queued iteration is recorded");
  assert_eq!(queued.pid, None);
  let events = stack.run_events(&child)?;
  assert!(run_records::terminal_outcome(&events, "iter-run-2")?.is_none());
  assert_eq!(stop_requests(&stack, &child, "iter-run-2")?, 1);
  settle_manager(&stack, &manager).await?;
  assert_eq!(child_reports(&stack, &manager)?.len(), 1);
  Ok(())
}

/// The iteration's finish landed and its after-run did not. The boot pass closes the child cancelled, and the parent
/// gets one report that carries the iteration's text.
#[tokio::test]
#[ignore = "integration"]
async fn startup_closes_a_loop_whose_iteration_finished_before_its_after_run() -> anyhow::Result<()>
{
  let stack = Stack::start("exit 0").await?;
  let summary = "[Synthetic loop 1] cancelled\n\niter one report";
  let (manager, child) =
    loop_child(&stack, marker("stopped", close_owed("cancelled", summary))).await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.record_terminal(&child, "iter-run-1", RunOutcomeKind::Success).await?;

  stack.boot().await?;

  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  assert_eq!(closes(&stack, &child)?[0]["sequence_outcome"], "cancelled");
  settle_manager(&stack, &manager).await?;
  let reports = child_reports(&stack, &manager)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "cancelled");
  assert!(reports[0]["summary"].as_str().unwrap_or_default().contains("iter one report"));
  Ok(())
}

/// A dead iteration drains its result after the sequence controller marks the loop interrupted and closes its child.
#[tokio::test]
#[ignore = "integration"]
async fn startup_interrupts_a_loop_whose_iteration_process_died_and_names_the_drain()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let (manager, child) =
    loop_child(&stack, marker("running", close_owed("failed", "[Synthetic loop 1] failed")))
      .await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stack.launch(&child, "iter-run-1", 424_902, "1-424000").await?;
  stage_raw_result(&stack.store().run_dir(&child, "iter-run-1"), Duration::from_secs(3600))?;

  stack.boot().await?;
  // The dead iteration's drain lands its end after the boot pass returns.
  settle_until(|| Ok(stack.store().task_state(&child)? == "cancelled")).await?;

  assert_eq!(stack.read_marker(&child)?.status, "interrupted");
  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  assert_eq!(closes(&stack, &child)?.len(), 1);
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&child)?, "iter-run-1")?,
    Some(RunOutcomeKind::Success)
  );
  Ok(())
}

/// A live iteration keeps its child open. The boot pass marks the loop interrupted and leaves the process running, and
/// its re-attach runs in the background until the process finishes.
#[tokio::test]
#[ignore = "integration"]
async fn startup_leaves_a_live_iterations_child_open_until_its_finish() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  let (manager, child) =
    loop_child(&stack, marker("running", close_owed("failed", "[Synthetic loop 1] failed")))
      .await?;
  iteration(&stack, &child, &manager, "iter-run-1", 1).await?;
  stage_raw_result(&stack.store().run_dir(&child, "iter-run-1"), Duration::from_secs(1))?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.expect("the live process has a stat line");
  stack.launch(&child, "iter-run-1", live.id(), &pid_start).await?;

  stack.boot().await?;
  let key = (child.clone(), "iter-run-1".to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;

  assert_eq!(stack.read_marker(&child)?.status, "interrupted");
  assert_eq!(stack.store().task_state(&child)?, "open");
  assert!(closes(&stack, &child)?.is_empty());
  assert!(live.try_wait()?.is_none(), "the startup pass leaves the live iteration running");
  live.kill()?;
  live.wait()?;
  settle_until(|| Ok(!stack.adapter.resume_follows().contains(&key))).await?;
  assert_eq!(stack.store().task_state(&child)?, "cancelled");
  assert_eq!(closes(&stack, &child)?.len(), 1);
  Ok(())
}

/// The text an out-of-space error carries, as the store flattens it.
fn enospc_text() -> String {
  std::io::Error::from_raw_os_error(libc::ENOSPC).to_string()
}

/// Poll until `condition` holds, failing at the file's deadline.
async fn settle_until(mut condition: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while !condition()? {
    anyhow::ensure!(
      Instant::now() < deadline,
      "the condition did not hold before the test deadline"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

/// Poll until `condition` holds, yielding to the runtime between polls so the tasks it waits on run. It never sleeps,
/// so a test that waits on it has no clock in its ordering. Fails at the file's deadline.
async fn yield_until(mut condition: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while !condition()? {
    anyhow::ensure!(
      Instant::now() < deadline,
      "the condition did not hold before the test deadline"
    );
    tokio::task::yield_now().await;
  }
  Ok(())
}

/// A restart before the follow-up of a work run that an outside SIGTERM stopped reports nothing to
/// the parent when the run's continuation exists: the continuation owns the follow-up, as the live
/// end does.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_of_a_sigterm_stopped_run_with_its_continuation_reports_nothing()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-stopped", RunKind::Work).await?;
  stack.record_terminal(&worker.id, "run-stopped", RunOutcomeKind::Failed).await?;
  let continuation_id =
    TaskExecutionAdapter::outside_stop_continuation_id(&worker.id, "run-stopped");
  stack
    .register(RunRecord {
      retry_of_run_id: Some("run-stopped".to_string()),
      ..queued_run(&worker.id, &continuation_id, RunKind::Work)
    })
    .await?;

  stack.node_pass(&worker.id).await?;

  assert!(
    child_reports(&stack, &manager.id)?.is_empty(),
    "a stopped run's replay reports no failure"
  );
  assert!(
    stack.store().read_run_sync(&worker.id, &continuation_id)?.is_some(),
    "the continuation is kept"
  );
  Ok(())
}

/// A boot replay whose post-finish follow-up fails out of space keeps its end record. The retry
/// delivers the success-based report exactly once.
#[tokio::test]
#[ignore = "integration"]
async fn boot_retry_delivers_the_parent_report_once_after_a_follow_up_failure() -> anyhow::Result<()>
{
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-finished", RunKind::Work).await?;
  stack.fail_follow_up(1, &enospc_text());
  let _ = stack.finish(&worker.id, "run-finished", RunOutcomeKind::Success).await;
  let ended = stack.store().read_run_sync(&worker.id, "run-finished")?.and_then(|run| run.ended_at);
  assert!(ended.is_some(), "the end record landed before the follow-up failed");
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  stack.boot().await?;

  settle_manager(&stack, &manager.id).await?;
  let reports = child_reports(&stack, &manager.id)?;
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "completed");
  let fresh = stack.store().read_run_sync(&worker.id, "run-finished")?.and_then(|run| run.ended_at);
  assert_eq!(fresh, ended, "the replay keeps the live end time");
  Ok(())
}

/// The end record is empty and a boot follow-up fails out of space. The node is handed to the end-landing retry, whose
/// first round completes the follow-up, and the end time stays the raw log's last write.
#[tokio::test]
#[ignore = "integration"]
async fn boot_retry_repairs_a_half_written_end_record_after_a_follow_up_failure()
-> anyhow::Result<()> {
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-half-written", RunKind::Work).await?;
  stack.fail_follow_up(1, &enospc_text());
  stack
    .finish(&worker.id, "run-half-written", RunOutcomeKind::Success)
    .await
    .expect_err("the follow-up fails");
  half_write_end_record(&stack, &worker.id, "run-half-written")?;
  let raw_mtime = stage_raw_result(
    &stack.store().run_dir(&worker.id, "run-half-written"),
    Duration::from_secs(1800),
  )?;
  stack.fail_follow_up(1, &enospc_text());
  assert_eq!(stack.store().task_state(&worker.id)?, "open");

  stack.boot().await?;

  assert!(
    log.text().contains("No space left on device"),
    "the boot pass logs the out-of-space node: {}",
    log.text()
  );
  settle_until(|| Ok(stack.store().task_state(&worker.id)? == "completed")).await?;
  let run =
    stack.store().read_run_sync(&worker.id, "run-half-written")?.expect("the run is recorded");
  let ended_at = run.ended_at.expect("the repair fills the end time");
  let delta = ended_at.into_inner() - OffsetDateTime::from(raw_mtime);
  assert!(delta.abs() < time::Duration::seconds(1), "ended_at is the raw log's last write");
  assert_eq!(run.exit_code, Some(0));
  Ok(())
}

/// A boot follow-up that fails for a reason other than space is tried again while the server runs.
#[tokio::test]
#[ignore = "integration"]
async fn boot_non_space_follow_up_failure_is_tried_again() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  let eacces = std::io::Error::from_raw_os_error(libc::EACCES).to_string();
  stack.queue_run(&worker.id, "run-finished", RunKind::Work).await?;
  stack.fail_follow_up(1, &eacces);
  stack
    .finish(&worker.id, "run-finished", RunOutcomeKind::Success)
    .await
    .expect_err("the follow-up fails");
  half_write_end_record(&stack, &worker.id, "run-finished")?;
  stack.fail_follow_up(1, &eacces);

  stack.boot().await?;

  assert!(
    log.text().contains("Permission denied"),
    "the boot pass logs the failed node: {}",
    log.text()
  );
  settle_until(|| Ok(stack.store().task_state(&worker.id)? == "completed")).await?;
  settle_until(|| Ok(marker_failed_sessions(&stack)? == Value::Null)).await?;
  Ok(())
}

/// A node whose boot pass fails while its turn's process is dead is tried again: the turn's end is recorded and the
/// waiting message starts one run, without a restart.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_pass_is_tried_until_the_waiting_message_starts_a_run() -> anyhow::Result<()> {
  let (stack, _manager_id, worker_id) =
    ending_worker(false, vec![result_script("done"); 4]).await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(20));
  ending_run(&stack, &worker_id, "run-dead", Vec::new()).await?;
  stack.launch(&worker_id, "run-dead", DEAD_PID, DEAD_PID_START).await?;
  stage_raw_result(&stack.store().run_dir(&worker_id, "run-dead"), Duration::from_secs(60))?;
  let admitted = stack
    .dispatch
    .admit_input(&worker_id, event_types::USER, "queued before the boot", "user", json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  let consuming = |stack: &Stack| -> anyhow::Result<usize> {
    let records = stack.run_records(&worker_id)?;
    Ok(records.iter().filter(|run| run.input_event_ids.contains(&input_id)).count())
  };
  stack.adapter.inject_failure_for_test(&worker_id, Some(SYNTHETIC_PASS_FAILURE));

  stack.boot().await?;
  settle_until(|| Ok(stack.adapter.injected_failure_hits_for_test(&worker_id) >= 3)).await?;
  assert_eq!(consuming(&stack)?, 0);
  assert_eq!(marker_failed_sessions(&stack)?, json!([worker_id]), "written down until a success");
  stack.adapter.inject_failure_for_test(&worker_id, None);

  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  settle_until(|| Ok(consuming(&stack)? == 1)).await?;
  assert!(run_records::terminal_outcome(&stack.run_events(&worker_id)?, "run-dead")?.is_some());
  assert_eq!(marker_failed_sessions(&stack)?, Value::Null);
  assert_eq!(consuming(&stack)?, 1, "one run for the one input");
  Ok(())
}

/// The retry of a failed pass waits while this process follows the node's run, and starts no second follow.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_pass_retry_starts_no_second_follow() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(20));
  let worker = stack.node("worker", None, TaskProfile::Worker, Some(script_run_spec())).await?;
  stack.queue_run(&worker.id, "run-live", RunKind::Work).await?;
  stage_raw_result(&stack.store().run_dir(&worker.id, "run-live"), Duration::from_secs(1))?;
  let mut live = Command::new("/bin/sleep")
    .arg("30")
    .env(CHARLIEBOT_HOME_ENV, stack.home.path())
    .process_group(0)
    .spawn()?;
  guard.track(live.id());
  let pid_start = identity::pin_process_identity(live.id())
    .pid_start
    .context("the live process has a stat line")?;
  stack.launch(&worker.id, "run-live", live.id(), &pid_start).await?;
  stack.node_pass(&worker.id).await?;
  let key = (worker.id.clone(), "run-live".to_string());
  settle_until(|| Ok(stack.adapter.resume_follows().contains(&key))).await?;
  let passes = stack.adapter.reconcile_node_calls();

  stack.adapter.start_failed_pass_retry_for_test(&worker.id);
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_eq!(stack.adapter.reconcile_node_calls(), passes, "no pass over a followed run");
  assert_eq!(stack.adapter.resume_follows().len(), 1);

  live.kill()?;
  live.wait()?;
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  Ok(())
}

/// The retry of a failed pass leaves alone a closed node, and a node whose work went on after the failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_pass_retry_leaves_a_closed_or_moved_on_node_alone() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(100));
  let closed = add_recovery_worker(
    &stack,
    "closed-worker",
    "run-closed",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  let moved = stack.node("moved-worker", None, TaskProfile::Worker, None).await?;
  let passes = stack.adapter.reconcile_node_calls();

  stack.adapter.start_failed_pass_retry_for_test(&closed.id);
  stack.adapter.start_failed_pass_retry_for_test(&moved.id);
  stack.queue_run(&moved.id, "run-later", RunKind::Work).await?;
  stack.launch(&moved.id, "run-later", DEAD_PID, DEAD_PID_START).await?;
  stack.record_terminal(&moved.id, "run-later", RunOutcomeKind::Success).await?;

  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  assert_eq!(stack.adapter.reconcile_node_calls(), passes, "neither node takes a pass");
  Ok(())
}

/// The manager turn's MASTER_DONE write fails out of space, so the turn lands no terminal fact. The retry's node pass
/// re-attaches the dead turn through the master queue, and the resumed follow lands the end record with the raw log's
/// last write time.
#[tokio::test]
#[ignore = "integration"]
async fn manager_turn_master_done_enospc_retries_through_master_queue() -> anyhow::Result<()> {
  let stack =
    Stack::start(r#"printf '%s\n' '{"type":"result","subtype":"success","result":"turn result"}'"#)
      .await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let guard = ProcessGroupGuard::new();
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::MASTER_DONE,
    &[manager.id.as_str()],
    1,
    libc::ENOSPC,
  );
  stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "Take off.", "user", json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&manager.id).await?;
  let run_id = decision["run_id"].as_str().expect("the manager dispatch names its run").to_string();

  settle_until(|| {
    Ok(stack.store().read_run_sync(&manager.id, &run_id)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let pid = stack
    .store()
    .read_run_sync(&manager.id, &run_id)?
    .and_then(|run| run.pid)
    .expect("the turn records its pid");
  guard.track(pid);
  settle_until(|| {
    Ok(run_records::terminal_outcome(&stack.run_events(&manager.id)?, &run_id)?.is_some())
  })
  .await?;

  assert_eq!(
    fault.hits(),
    [Hit::Failed, Hit::Written],
    "the live MASTER_DONE failed and the retry's write landed"
  );
  let run = stack.store().read_run_sync(&manager.id, &run_id)?.expect("the run is recorded");
  let outcome = run_records::terminal_outcome(&stack.run_events(&manager.id)?, &run_id)?;
  assert_eq!(outcome, Some(RunOutcomeKind::Success));
  let raw_log = stack.store().run_dir(&manager.id, &run_id).join(RAW_LOG_NAME);
  let raw_mtime = std::fs::metadata(&raw_log)?.modified()?;
  let ended_at = run.ended_at.expect("the retry lands the end time").into_inner();
  let raw_written = OffsetDateTime::from(raw_mtime);
  let delta = ended_at - raw_written;
  assert!(
    delta.abs() < time::Duration::seconds(1),
    "ended_at {ended_at} is not the raw log's write {raw_written}"
  );

  let follow = (manager.id.clone(), run_id.clone());
  settle_until(|| Ok(!stack.adapter.resume_follows().contains(&follow))).await?;
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_stops_a_launched_run_on_a_closed_worker() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  let process_guard = ProcessGroupGuard::new();
  let mut command = Command::new("/bin/sleep");
  command.arg("60").env(CHARLIEBOT_HOME_ENV, stack.home.path()).process_group(0);
  let mut process = command.spawn()?;
  let pid = process.id();
  process_guard.track(pid);
  let pid_start =
    identity::read_pid_stat(pid).context("reading the synthetic worker pid")?.pid_start;
  stack.queue_run(&worker.id, "run-live-closed", RunKind::Work).await?;
  stack.launch(&worker.id, "run-live-closed", pid, &pid_start).await?;

  let guard = stack.store().control_lock().await;
  let request_id = "cancel-before-stop-fact";
  let close_event = charliebot_store::control_events::build_control_event(
    event_types::TASK_CLOSED,
    "user",
    &worker.id,
    Some(&charliebot_store::control_events::stable_close_event_id(&worker.id, request_id)),
    None,
    [
      ("request_id".to_string(), json!(request_id)),
      ("outcome".to_string(), json!("cancelled")),
      ("summary".to_string(), json!("stop")),
      ("result_refs".to_string(), json!([])),
      ("run_ids".to_string(), json!([])),
      ("report_to".to_string(), Value::Null),
    ],
  );
  stack.store().append_control_fact(&guard, &worker.id, close_event).await?;
  drop(guard);

  stack.node_pass(&worker.id).await?;

  let events = stack.run_events(&worker.id)?;
  let stop_ids = stop_request_ids(&events, "run-live-closed");
  assert_eq!(stop_ids, [closed_task_stop("run-live-closed")]);
  assert_eq!(
    run_records::terminal_outcome(&events, "run-live-closed")?,
    Some(RunOutcomeKind::Interrupted)
  );
  assert!(process.try_wait()?.is_some());
  Ok(())
}

/// A node pass that a retry runs skips worker and manager runs this process already drives, so no second follower or
/// review starts.
#[tokio::test]
#[ignore = "integration"]
async fn a_retry_round_skips_the_runs_this_process_already_drives() -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", None, TaskProfile::Worker, None).await?;
  for (run_id, pid) in [("run-inflight", 424_811), ("run-followed", 424_812)] {
    stack.queue_run(&worker.id, run_id, RunKind::Work).await?;
    stack.launch(&worker.id, run_id, pid, "1-424000").await?;
  }
  stack.queue_run(&worker.id, "run-work", RunKind::Work).await?;
  stack.finish(&worker.id, "run-work", RunOutcomeKind::Success).await?;
  let pending = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    ..queued_run(&worker.id, "review-pending", RunKind::Review)
  };
  stack.register(pending).await?;

  let driven = |run: &RunRecord| run.id == "run-inflight" || run.id == "run-followed";
  let driven_filter: &(dyn Fn(&RunRecord) -> bool + Sync) = &driven;
  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &stack.features,
    &stack.adapter,
    &worker.id,
    &mut counters,
    Some(driven_filter),
    None,
  )
  .await?;

  for run_id in ["run-inflight", "run-followed"] {
    let run = stack.store().read_run_sync(&worker.id, run_id)?.expect("the driven run is recorded");
    assert!(run.pid.is_some(), "the driven run keeps its process");
    assert!(run_records::terminal_outcome(&stack.run_events(&worker.id)?, run_id)?.is_none());
  }
  assert_eq!(
    run_ids_of_kind(&stack, &worker.id, RunKind::Review)?,
    ["review-pending"],
    "no second review"
  );

  stack.queue_run(&manager.id, "run-manager-followed", RunKind::ManagerTurn).await?;
  stack.launch(&manager.id, "run-manager-followed", 424_813, "1-424000").await?;
  let manager_driven = |run: &RunRecord| run.id == "run-manager-followed";
  let manager_filter: &(dyn Fn(&RunRecord) -> bool + Sync) = &manager_driven;
  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &stack.features,
    &stack.adapter,
    &manager.id,
    &mut counters,
    Some(manager_filter),
    None,
  )
  .await?;
  let manager_run = stack
    .store()
    .read_run_sync(&manager.id, "run-manager-followed")?
    .expect("the queued manager follow is recorded");
  assert!(manager_run.pid.is_some());
  assert!(
    run_records::terminal_outcome(&stack.run_events(&manager.id)?, &manager_run.id)?.is_none()
  );

  Ok(())
}

/// A PATCH that crashed after its subtree scope swapped the metadata. The retry lands the interrupted subtree fact
/// before it applies the node scope, so each scope has exactly one fact, in order.
#[tokio::test]
#[ignore = "integration"]
async fn two_scope_prompt_patch_retry_repairs_a_crash_between_scopes() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let leaf = stack.node("leaf", None, TaskProfile::Worker, None).await?;
  let subtree_ref = crash_after_subtree_swap(&stack, &leaf.id, "subtree rule\n")?;
  let node_ref = stack.store().store_prompt_body("node rule\n")?;
  let retry = PatchTask {
    subtree_prompt: Some(Some("subtree rule\n".to_string())),
    node_prompt: Some(Some("node rule\n".to_string())),
    ..Default::default()
  };

  let patched =
    stack.store().patch_task(&leaf.id, retry, TaskCaller::Operator, &*stack.dispatch).await?;

  assert_eq!(patched.subtree_prompt_ref.as_deref(), Some(subtree_ref.as_str()));
  assert_eq!(patched.node_prompt_ref.as_deref(), Some(node_ref.as_str()));
  let facts = prompt_facts(&stack, &leaf.id)?;
  let landed: Vec<(&str, &str)> = facts
    .iter()
    .map(|fact| {
      (fact["scope"].as_str().unwrap_or_default(), fact["new_ref"].as_str().unwrap_or_default())
    })
    .collect();
  assert_eq!(landed, [("subtree", subtree_ref.as_str()), ("node", node_ref.as_str())]);
  Ok(())
}

/// The boot sweep lands the fact of an interrupted prompt edit once. Later passes find the fact in place and append
/// nothing.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_sweep_lands_an_interrupted_prompt_fact_once() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let leaf = stack.node("leaf", None, TaskProfile::Worker, None).await?;
  let subtree_ref = crash_after_subtree_swap(&stack, &leaf.id, "rule\n")?;
  assert!(prompt_facts(&stack, &leaf.id)?.is_empty(), "the crash left the fact unappended");

  stack.boot().await?;
  let first = prompt_facts(&stack, &leaf.id)?;
  assert_eq!(first.len(), 1, "the first pass lands the fact");
  assert_eq!(first[0]["new_ref"], subtree_ref);
  stack.boot().await?;
  stack.boot().await?;
  assert_eq!(prompt_facts(&stack, &leaf.id)?, first, "the later passes append nothing");
  Ok(())
}

/// A root node under a fixed session id. The boot pass visits the session directories in sorted order, so the id
/// decides which node the pass reaches first.
async fn node_with_id(
  stack: &Stack,
  session_id: &str,
  profile: TaskProfile,
) -> anyhow::Result<SessionMetadata> {
  let request = CreateTask {
    request_id: format!("create-{session_id}"),
    task_parent_id: None,
    profile,
    // A worker's task text is its Goal source, so a worker request with none gets one named by its request id.
    task: (profile == TaskProfile::Worker)
      .then(|| TaskSpec { goal: session_id.to_string(), ..TaskSpec::default() }),
    name: Some(format!("Synthetic {session_id}")),
    backend: Some(BACKEND_ID.to_string()),
    group: None,
    session_id: Some(session_id.to_string()),
  };
  Ok(stack.store().create_task(request, TaskCaller::Operator, Map::new()).await?)
}

/// Boot a home holding a sequence node with one queued run of `sequence_kind` and a manager node with one dead turn.
/// `sequence_first` gives the sequence node the id the boot pass reaches first, or the one it reaches second.
/// `register_cron` registers the cron controller; without it no controller claims `sequence_kind`.
async fn boot_past_a_queued_sequence_run(
  sequence_kind: &str,
  run_kind: RunKind,
  sequence_first: bool,
  register_cron: bool,
) -> anyhow::Result<()> {
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = if register_cron {
    Stack::start_with_cron_controller("exit 0").await?
  } else {
    Stack::start("exit 0").await?
  };
  // The drain builds the manager run's child environment, which signs a run token with `charliebot.access_key`.
  std::fs::write(
    stack.cfg.credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )?;
  let (sequence_id, manager_id) = if sequence_first {
    ("synthetic-node-a", "synthetic-node-b")
  } else {
    ("synthetic-node-b", "synthetic-node-a")
  };
  let sequence = node_with_id(&stack, sequence_id, TaskProfile::Worker).await?;
  let manager = node_with_id(&stack, manager_id, TaskProfile::Manager).await?;
  let sequence_ref = SequenceRef {
    kind: sequence_kind.to_string(),
    owner_ref: "synthetic-owner".to_string(),
    position: 0,
  };
  let queued = RunRecord {
    sequence_ref: Some(sequence_ref),
    ..queued_run(&sequence.id, "run-sequence", run_kind)
  };
  stack.register(queued).await?;
  stack.queue_run(&manager.id, "run-manager-dead", RunKind::ManagerTurn).await?;
  stack.launch(&manager.id, "run-manager-dead", 424_821, "1-424000").await?;

  let counters = stack.boot().await.expect("the boot pass returns Ok");

  assert_eq!(counters.nodes, 2, "the boot pass visits both nodes");
  assert_eq!(counters.drained, 1, "the manager node drains its dead turn");
  settle_manager(&stack, &manager.id).await?;
  let manager_events = stack.run_events(&manager.id)?;
  assert!(
    run_records::terminal_outcome(&manager_events, "run-manager-dead")?.is_some(),
    "the manager node recovers its dead turn while the sequence node is visited"
  );
  let recorded =
    stack.store().read_run_sync(&sequence.id, "run-sequence")?.expect("the queued run is recorded");
  assert_eq!(recorded.pid, None, "the queued sequence run never launches during recovery");
  let sequence_events = stack.run_events(&sequence.id)?;
  let outcome = run_records::terminal_outcome(&sequence_events, "run-sequence")?;
  if register_cron {
    assert_eq!(
      counters.followups, 1,
      "the registered cron controller recovers the queued sequence run"
    );
    assert_eq!(
      outcome, None,
      "the cron controller leaves the queued sequence run without a terminal fact"
    );
  } else {
    assert_eq!(
      outcome,
      Some(RunOutcomeKind::Interrupted),
      "no controller claims the kind, so the queued run takes the generic interrupted finish"
    );
  }
  assert!(
    !log.text().contains("task_recovery_node_failed"),
    "the sequence node fails no node pass: {}",
    log.text()
  );
  Ok(())
}

/// A loop child that a prior process left running beside its manager's dead turn: the registered controller marks the
/// loop interrupted, and the boot pass drains the manager's turn past it.
#[tokio::test]
#[ignore = "integration"]
async fn a_running_loop_beside_a_dead_manager_turn_leaves_the_turn_to_recover() -> anyhow::Result<()>
{
  // The loop kind is the synthetic controller's; the improve controller itself is registered by charliebot-improve.
  let stack = Stack::start("exit 0").await?;
  // The drain builds the manager run's child environment, which signs a run token with `charliebot.access_key`.
  stack.write_access_key()?;
  let (manager, child) = loop_child(&stack, marker("running", None)).await?;
  stack.queue_run(&manager, "run-manager-dead", RunKind::ManagerTurn).await?;
  stack.launch(&manager, "run-manager-dead", 424_821, "1-424000").await?;

  let counters = stack.boot().await?;

  assert_eq!(counters.drained, 1, "the manager node drains its dead turn");
  assert_eq!(stack.read_marker(&child)?.status, "interrupted");
  settle_manager(&stack, &manager).await?;
  let manager_events = stack.run_events(&manager)?;
  assert!(
    run_records::terminal_outcome(&manager_events, "run-manager-dead")?.is_some(),
    "the manager node recovers its dead turn beside the loop"
  );
  Ok(())
}

/// A queued run of a kind that no controller claims takes the generic path: the boot pass finishes it as interrupted
/// and logs no node failure, and the manager node still recovers its dead turn, with the sequence node first and with
/// it second.
#[tokio::test]
#[ignore = "integration"]
async fn an_unclaimed_sequence_node_leaves_the_manager_node_to_recover() -> anyhow::Result<()> {
  for sequence_first in [true, false] {
    boot_past_a_queued_sequence_run("synthetic-unclaimed", RunKind::Work, sequence_first, false)
      .await
      .with_context(|| format!("with the sequence node first: {sequence_first}"))?;
  }
  Ok(())
}

/// A cron sequence node in both node orders: the registered cron controller recovers the queued run without launching
/// it, while the manager node still drains its dead turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_cron_node_leaves_the_manager_node_to_recover() -> anyhow::Result<()> {
  for sequence_first in [true, false] {
    boot_past_a_queued_sequence_run("cron", RunKind::ScheduledStep, sequence_first, true)
      .await
      .with_context(|| format!("with the sequence node first: {sequence_first}"))?;
  }
  Ok(())
}

/// fills ended_at from the raw log's last write and exit_code from its result line, and writes no second end record.
#[tokio::test]
#[ignore = "integration"]
async fn retry_repairs_a_half_written_end_record_from_the_raw_log() -> anyhow::Result<()> {
  let stack =
    Stack::start(r#"printf '%s\n' '{"type":"result","subtype":"success","result":"work done"}'"#)
      .await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let task = TaskSpec { goal: "do the work".to_string(), ..TaskSpec::default() };
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, Some(task)).await?;
  let fault = write_faults::inject_run_record_write_fault(stack.store(), true, 1, libc::ENOSPC);

  stack
    .dispatch
    .admit_input(&worker.id, event_types::USER, "Start the task.", "user", json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&worker.id).await?;
  let run_id = decision["run_id"].as_str().expect("the dispatch names its run").to_string();
  assert_eq!(stack.wait_terminal(&worker.id, &run_id).await?, RunOutcomeKind::Success);

  let hits = fault.hits();
  assert_eq!(
    hits[..2],
    [Hit::Failed, Hit::Written],
    "the end write failed once; the retry's write landed"
  );
  let raw_log = stack.store().run_dir(&worker.id, &run_id).join(RAW_LOG_NAME);
  let raw_written = OffsetDateTime::from(std::fs::metadata(&raw_log)?.modified()?);
  let run = stack.store().read_run_sync(&worker.id, &run_id)?.expect("the run is recorded");
  let ended_at = run.ended_at.expect("the retry lands the end time").into_inner();
  let delta = ended_at - raw_written;
  assert!(
    delta.abs() < time::Duration::seconds(1),
    "ended_at {ended_at} is not the raw log's write {raw_written}"
  );
  assert_eq!(run.exit_code, Some(0), "the raw log's successful result event");
  let finished = stack
    .run_events(&worker.id)?
    .iter()
    .filter(|event| {
      event["type"].as_str() == Some(event_types::RUN_FINISHED)
        && event["run_id"].as_str() == Some(run_id.as_str())
    })
    .count();
  assert_eq!(finished, 1, "the retry never wrote a second end record");
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  // The success reports to the manager; wait for the turn it launches before the stack drops.
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  settle_until(|| Ok(!stack.run_ids_of_kind(&manager.id, RunKind::ManagerTurn)?.is_empty()))
    .await?;
  settle_manager(&stack, &manager.id).await?;
  assert!(stack.dispatch.pending_inputs(&manager.id)?.is_empty());
  Ok(())
}
/// delivers the failed report exactly once.
#[tokio::test]
#[ignore = "integration"]
async fn boot_node_out_of_space_hands_node_to_retry() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(50));
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&worker.id, "run-failed", RunKind::Work).await?;
  stack.finish(&worker.id, "run-failed", RunOutcomeKind::Failed).await?;
  assert!(child_reports(&stack, &manager.id)?.is_empty());

  let fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::CHILD_REPORT,
    &[manager.id.as_str()],
    1,
    libc::ENOSPC,
  );
  stack.boot().await?;

  settle_until(|| Ok(child_reports(&stack, &manager.id)?.len() == 1)).await?;
  assert!(
    fault.hits().contains(&Hit::Failed),
    "the boot pass's delivery write failed out of space"
  );
  assert_eq!(child_reports(&stack, &manager.id)?[0]["outcome"], "failed");
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  assert_eq!(child_reports(&stack, &manager.id)?.len(), 1, "exactly one report");
  Ok(())
}

fn boot_marker_path(stack: &Stack) -> PathBuf {
  charliebot_core::home::boot_recovery_marker_path(&stack.cfg.charliebot_home)
}

fn write_boot_marker(stack: &Stack, pass_started_at: &str) -> anyhow::Result<()> {
  let path = boot_marker_path(stack);
  std::fs::create_dir_all(path.parent().expect("boot marker has a parent directory"))?;
  std::fs::write(&path, format!("{{\"pass_started_at\": \"{pass_started_at}\"}}"))?;
  Ok(())
}

/// Backdates a session's two durable files to `before` ahead of the boot marker. A skip needs both files past the
/// mtime slack before the marker.
fn backdate_durable_files(stack: &Stack, session_id: &str, before: Duration) -> anyhow::Result<()> {
  let marker: Value = serde_json::from_slice(&std::fs::read(boot_marker_path(stack))?)?;
  let pass_started_at = UtcDateTime::parse(
    marker["pass_started_at"].as_str().context("the marker has no pass start")?,
  )?;
  let stamp = SystemTime::from(pass_started_at.into_inner()) - before;
  for path in [stack.store().chat_events_path(session_id), stack.store().metadata_path(session_id)]
  {
    File::open(path)?.set_modified(stamp)?;
  }
  Ok(())
}

#[derive(Default)]
struct RecoveryWorkerOptions {
  task: Option<TaskSpec>,
  outcome: Option<RunOutcomeKind>,
  sequence_ref: Option<SequenceRef>,
  worktree_path: Option<String>,
  close: bool,
}

async fn add_recovery_worker(
  stack: &Stack,
  request_id: &str,
  run_id: &str,
  options: RecoveryWorkerOptions,
) -> anyhow::Result<SessionMetadata> {
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node(request_id, Some(&manager.id), TaskProfile::Worker, options.task).await?;
  let mut run = synthetic_run(&worker.id, run_id, RunKind::Work);
  run.backend = Some(BACKEND_ID.to_string());
  run.model = Some(format!("{BACKEND_ID}-model"));
  run.sequence_ref = options.sequence_ref;
  run.worktree_path = options.worktree_path;
  stack.register(run).await?;
  if let Some(outcome) = options.outcome {
    stack.record_terminal(&worker.id, run_id, outcome).await?;
  }
  if options.close {
    stack.close(&worker.id, "close-worker").await?;
  }
  Ok(worker)
}

const GOLDEN_MARKER_FIXTURE: &str = include_str!("fixtures/boot_recovery_marker_golden.json");

fn recorded_marker_instant(path: &Path) -> anyhow::Result<String> {
  let fixture: Value = serde_json::from_str(GOLDEN_MARKER_FIXTURE)?;
  anyhow::ensure!(
    fixture["base_commit"] == "d4021ce3993d7e36b2709f00caf578e1f8541407",
    "the marker fixture names its base commit"
  );
  let cases = fixture["cases"].as_array().context("the marker fixture has cases")?;
  anyhow::ensure!(cases.len() == 1, "the marker fixture has one case");
  let case = &cases[0];
  let placeholder = case["request"]["marker"]["pass_started_at"]
    .as_str()
    .context("the marker fixture has a timestamp placeholder")?;
  let marker: Value = serde_json::from_slice(&std::fs::read(path)?)?;
  let pass_started_at =
    marker["pass_started_at"].as_str().context("the marker has no pass start")?.to_string();
  let mut normalized_marker = marker;
  normalized_marker["pass_started_at"] = Value::String(placeholder.to_string());
  assert_eq!(normalized_marker, case["request"]["marker"]);
  let expected =
    case["expected"].as_str().context("the marker fixture has an expected timestamp")?;
  Ok(expected.replace(placeholder, &pass_started_at))
}

fn path_lexists(path: &Path) -> anyhow::Result<bool> {
  match path.symlink_metadata() {
    Ok(_) => Ok(true),
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      Ok(false)
    }
    Err(error) => Err(error.into()),
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn clean_boot_writes_marker_and_the_next_boot_skips_a_closed_worker() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let worker = add_recovery_worker(
    &stack,
    "worker",
    "run-success",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  let marker_path = boot_marker_path(&stack);
  assert!(!marker_path.exists(), "a new home has no boot-recovery marker");

  let first = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(first.nodes, 2);
  assert_eq!(first.full, 2);
  assert_eq!(first.skipped, 0);
  let first_marker: Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
  let first_time = first_marker["pass_started_at"]
    .as_str()
    .expect("marker stores its pass start time")
    .to_string();
  assert!(
    !marker_path.with_extension("json.tmp").exists(),
    "the atomic rename consumes the temp file"
  );

  // The first pass's files sit within the mtime slack of its marker, so they are backdated past it before pass 2.
  backdate_durable_files(&stack, &worker.id, Duration::from_secs(2))?;
  let second = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(second.nodes, 2);
  assert_eq!(second.full, 1);
  assert_eq!(second.skipped, 1);
  assert_eq!(second.marker.as_deref(), Some(first_time.as_str()));
  assert_eq!(second.keep_reasons.get("state_open"), Some(&1));
  assert_eq!(stack.store().run_backend(&worker.id).as_deref(), Some(BACKEND_ID));
  let second_marker: Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
  assert!(
    second_marker["pass_started_at"].as_str().expect("marker stores its pass start time")
      > first_time.as_str()
  );
  Ok(())
}

/// A queued manager-turn record; its `started_at` fixes the records' `(started_at, id)` order.
fn manager_turn(session_id: &str, run_id: &str, started_at: &str) -> RunRecord {
  let mut run = synthetic_run(session_id, run_id, RunKind::ManagerTurn);
  run.backend = Some(BACKEND_ID.to_string());
  run.started_at = Some(UtcDateTime::parse(started_at).expect("the fixture datetime parses"));
  run
}

/// Saves a close request owned by `owner_run_id`, as `TaskCompletion::save_close_request` writes it.
async fn save_close_request(
  stack: &Stack,
  session_id: &str,
  request_id: &str,
  owner_run_id: &str,
) -> anyhow::Result<()> {
  let guard = stack.store().control_lock().await;
  let event = charliebot_store::control_events::build_control_event(
    event_types::TASK_CLOSE_REQUESTED,
    charliebot_store::control_events::ACTOR_SYSTEM,
    session_id,
    Some(&charliebot_store::control_events::stable_close_request_event_id(session_id, request_id)),
    None,
    [
      ("request_id".to_string(), json!(request_id)),
      ("owner_run_id".to_string(), json!(owner_run_id)),
      ("summary".to_string(), json!("page delivered")),
      ("result_refs".to_string(), json!([format!("run:{owner_run_id}")])),
      ("run_ids".to_string(), json!([owner_run_id])),
    ],
  );
  stack.store().append_control_fact(&guard, session_id, event).await?;
  Ok(())
}

/// Lands a run's terminal fact through the store alone, as the crash window the boot replay covers does: the durable
/// write is in, the completion follow-up never ran.
async fn land_finish_alone(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<()> {
  let guard = stack.store().control_lock().await;
  stack
    .store()
    .record_finish_locked(guard, session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
    .await?;
  Ok(())
}

/// The boot walk rechecks a saved close request against the run-records snapshot: the newest run replays its own
/// close once, and a close owned by an earlier run stays voided by a newer run in the same records.
#[tokio::test]
#[ignore = "integration"]
async fn boot_replay_rechecks_close_requests_against_the_run_snapshot() -> anyhow::Result<()> {
  for (label, overtaken) in
    [("the newest run replays its close", false), ("a newer run voids the earlier close", true)]
  {
    let stack = Stack::start("exit 0").await?;
    let manager = stack.node("close-manager", None, TaskProfile::Manager, None).await?;
    stack.register(manager_turn(&manager.id, "owner-run", "2026-10-18T10:00:00Z")).await?;
    save_close_request(&stack, &manager.id, "archive-owner", "owner-run").await?;
    land_finish_alone(&stack, &manager.id, "owner-run").await?;
    if overtaken {
      stack.register(manager_turn(&manager.id, "newer-run", "2026-10-18T10:01:00Z")).await?;
      land_finish_alone(&stack, &manager.id, "newer-run").await?;
    }
    recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
    let state = stack.store().task_state(&manager.id)?;
    if overtaken {
      assert_eq!(state, "open", "{label}");
    } else {
      assert_eq!(state, "archived", "{label}");
    }
  }
  Ok(())
}

/// A user's reopen voids the completed manager turn's saved close request before the next boot replays it.
#[tokio::test]
#[ignore = "integration"]
async fn boot_replay_does_not_repeat_a_close_voided_by_user_reopen() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("close-manager", None, TaskProfile::Manager, None).await?;
  stack.register(manager_turn(&manager.id, "owner-run", "2026-10-18T10:00:00Z")).await?;
  save_close_request(&stack, &manager.id, "archive-owner", "owner-run").await?;
  save_close_request(&stack, &manager.id, "archive-owner-second", "owner-run").await?;
  land_finish_alone(&stack, &manager.id, "owner-run").await?;
  stack.store().mark_unread(&manager.id).await?;
  stack.completion.recheck_close_requests(&manager.id, "owner-run").await?;
  assert_eq!(
    stack.store().task_state(&manager.id)?,
    "open",
    "the unread session waits for its view"
  );
  stack.store().mark_read_seen(&manager.id, None).await?;
  stack.completion.recheck_newest_close_requests(&manager.id).await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "archived");
  assert_eq!(closes_of(&stack, &manager.id)?, 1);

  stack
    .completion
    .restore_task(&manager.id, "reopen-owner", "sidebar unarchive", &CallerIdentity::Operator)
    .await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "open");
  let closes_before_boot = closes_of(&stack, &manager.id)?;

  let boot = Stack::start_on_home(
    Arc::clone(&stack.home),
    vec![script_option(BACKEND_ID, "exit 0")],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  recovery::reconcile_task_tree(&boot.features, &boot.adapter).await?;
  assert_eq!(boot.store().task_state(&manager.id)?, "open");
  assert_eq!(
    closes_of(&boot, &manager.id)?,
    closes_before_boot,
    "boot replay writes no second close"
  );
  Ok(())
}

/// The order a session log took before the fold applied replayed closes: a close, the user's reopen, then two
/// replayed closes that repeat the first close's id. Every reader reads the replayed close as the newest close, the
/// user's restore reopens the session, and the reopened session stays open after a fresh boot until a new close request
/// closes it.
#[tokio::test]
#[ignore = "integration"]
async fn a_restored_session_over_replayed_closes_reopens_and_a_later_close_closes()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("replay-manager", None, TaskProfile::Manager, None).await?;
  stack.register(manager_turn(&manager.id, "owner-run", "2026-10-18T10:00:00Z")).await?;
  save_close_request(&stack, &manager.id, "archive-owner", "owner-run").await?;
  land_finish_alone(&stack, &manager.id, "owner-run").await?;
  stack.store().mark_unread(&manager.id).await?;
  stack.completion.recheck_close_requests(&manager.id, "owner-run").await?;
  stack.store().mark_read_seen(&manager.id, None).await?;
  stack.completion.recheck_newest_close_requests(&manager.id).await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "archived");
  let first_close = stack
    .run_event_values(&manager.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .expect("the first close is in the log");

  let restored = stack
    .completion
    .restore_task(&manager.id, "reopen-owner", "sidebar unarchive", &CallerIdentity::Operator)
    .await?;
  assert_eq!(
    restored["restored"].as_array().map(Vec::len),
    Some(1),
    "the archived session is reopened"
  );
  for _ in 0..2 {
    let mut log =
      OpenOptions::new().append(true).open(stack.store().chat_events_path(&manager.id))?;
    Write::write_all(&mut log, format!("{first_close}\n").as_bytes())?;
  }
  stack.store().clear_chat_events_cache(&manager.id);
  assert_state_in_every_reader(&stack, &manager.id, "archived")?;

  let restored = stack
    .completion
    .restore_task(&manager.id, "reopen-again", "sidebar unarchive", &CallerIdentity::Operator)
    .await?;
  assert_eq!(
    restored["restored"].as_array().map(Vec::len),
    Some(1),
    "the replayed close leaves the session archived"
  );
  assert_state_in_every_reader(&stack, &manager.id, "open")?;

  let boot = Stack::start_on_home(
    Arc::clone(&stack.home),
    vec![script_option(BACKEND_ID, "exit 0")],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  recovery::reconcile_task_tree(&boot.features, &boot.adapter).await?;
  assert_state_in_every_reader(&boot, &manager.id, "open")?;
  let restored_again = boot
    .completion
    .restore_task(&manager.id, "reopen-third", "sidebar unarchive", &CallerIdentity::Operator)
    .await?;
  assert_eq!(restored_again["restored"], json!([]), "an open session has nothing to reopen");

  boot.register(manager_turn(&manager.id, "after-run", "2026-10-18T11:00:00Z")).await?;
  save_close_request(&boot, &manager.id, "archive-after", "after-run").await?;
  land_finish_alone(&boot, &manager.id, "after-run").await?;
  boot.store().mark_unread(&manager.id).await?;
  boot.completion.recheck_close_requests(&manager.id, "after-run").await?;
  boot.store().mark_read_seen(&manager.id, None).await?;
  boot.completion.recheck_newest_close_requests(&manager.id).await?;
  assert_eq!(
    boot.store().task_state(&manager.id)?,
    "archived",
    "a close request made after the restore closes"
  );
  Ok(())
}

/// The session's state is the same in the fold, the tail read and the listing.
fn assert_state_in_every_reader(
  stack: &Stack,
  session_id: &str,
  expected: &str,
) -> anyhow::Result<()> {
  assert_eq!(stack.store().task_state(session_id)?, expected, "the fold reads {expected}");
  assert_eq!(
    stack.store().task_state_fast(session_id)?,
    expected,
    "the tail read agrees with the fold"
  );
  let detail = stack.store().session_detail(session_id)?;
  assert_eq!(detail["task_state"], expected, "the session detail reads {expected}");
  assert_eq!(
    detail["archived"],
    expected != "open",
    "the session detail shows the same archive state"
  );
  let snapshot = stack.store().task_tree_snapshot()?;
  let page = stack.store().task_tree_page(&snapshot, None, true, None, 100)?;
  let row =
    page.rows.iter().find(|row| row.session_id == session_id).expect("the session is listed");
  assert_eq!(row.task_state, expected, "the listing reads the fold's state");
  assert_eq!(row.archived, expected != "open", "the listing shows the archive the fold reads");
  Ok(())
}

/// A close request owned by an ended manager turn waits while a later turn of the session is queued: `close_now` refuses a
/// session with a run that is live or waits to start (`run_blockers`). The close goes out once that turn can never start.
#[tokio::test]
#[ignore = "integration"]
async fn boot_replay_holds_a_close_while_a_queued_later_manager_turn_waits() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("close-manager", None, TaskProfile::Manager, None).await?;
  stack.register(manager_turn(&manager.id, "owner-run", "2026-10-18T10:00:00Z")).await?;
  save_close_request(&stack, &manager.id, "archive-owner", "owner-run").await?;
  land_finish_alone(&stack, &manager.id, "owner-run").await?;
  let mut queued = synthetic_run(&manager.id, "queued-run", RunKind::ManagerTurn);
  queued.backend = Some(BACKEND_ID.to_string());
  stack.register(queued).await?;
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "open", "the queued turn holds the close");
  stack
    .store()
    .request_stop(&manager.id, "queued-run", "the operator stopped the queued turn")
    .await?;
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(
    stack.store().task_state(&manager.id)?,
    "archived",
    "a turn that can never start releases the close"
  );
  Ok(())
}

/// Reopens `session_id` the way the user's reopen records it: an operator restore with the Slack mention's request id.
async fn reopen_by_user(stack: &Stack, session_id: &str, request_id: &str) -> anyhow::Result<()> {
  let caller = CallerIdentity::Operator;
  stack
    .completion
    .restore_task(session_id, request_id, "the user reopened the task", &caller)
    .await?;
  Ok(())
}

/// Closes a manager at a boot pass through the close request its successful owner run saved, then reopens it by the
/// user. The reopened manager keeps the request in its raw history.
async fn close_by_request_then_reopen(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  stack.register(manager_turn(session_id, "owner-run", "2026-10-18T10:00:00Z")).await?;
  save_close_request(stack, session_id, "archive-owner", "owner-run").await?;
  land_finish_alone(stack, session_id, "owner-run").await?;
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  anyhow::ensure!(
    stack.store().task_state(session_id)? == "archived",
    "the saved request closes the task first"
  );
  reopen_by_user(stack, session_id, "slack-mention:1797562642.337459").await
}

/// A reopened task keeps no close request from before its reopen: the boot pass that would replay the old request
/// leaves the task open and appends no close.
#[tokio::test]
#[ignore = "integration"]
async fn boot_keeps_a_reopened_task_open_and_appends_no_close() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("reopened-manager", None, TaskProfile::Manager, None).await?;
  close_by_request_then_reopen(&stack, &manager.id).await?;
  let closes = closes_of(&stack, &manager.id)?;

  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "open");
  assert_eq!(closes_of(&stack, &manager.id)?, closes, "the boot pass appends no close");
  Ok(())
}

/// A reopened task with an open child: the boot pass fails no node, and the task stays open.
#[tokio::test]
#[ignore = "integration"]
async fn boot_keeps_a_reopened_task_with_an_open_child_open() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("reopened-manager", None, TaskProfile::Manager, None).await?;
  let child = stack.node("reopened-child", Some(&manager.id), TaskProfile::Manager, None).await?;
  stack.close(&child.id, "child-closed-before-the-request").await?;
  close_by_request_then_reopen(&stack, &manager.id).await?;
  reopen_by_user(&stack, &child.id, "slack-mention:1797562642.337460").await?;
  let closes = closes_of(&stack, &manager.id)?;

  let log = LogCapture::default();
  let _subscriber = log.install();
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert!(
    !log.text().contains("task_recovery_node_failed"),
    "the boot pass fails no node: {}",
    log.text()
  );
  assert_eq!(stack.store().task_state(&manager.id)?, "open");
  assert_eq!(closes_of(&stack, &manager.id)?, closes, "the boot pass appends no close");
  Ok(())
}

/// The user's view and a run's end recheck a reopened task's close requests by the same rule: the task stays open.
#[tokio::test]
#[ignore = "integration"]
async fn user_view_and_run_end_keep_a_reopened_task_open() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("reopened-manager", None, TaskProfile::Manager, None).await?;
  close_by_request_then_reopen(&stack, &manager.id).await?;
  let closes = closes_of(&stack, &manager.id)?;

  stack.completion.recheck_newest_close_requests(&manager.id).await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "open", "the user's view keeps the task open");
  stack.completion.recheck_close_requests(&manager.id, "owner-run").await?;
  assert_eq!(stack.store().task_state(&manager.id)?, "open", "a run's end keeps the task open");
  assert_eq!(closes_of(&stack, &manager.id)?, closes, "neither recheck appends a close");
  Ok(())
}

/// A valid close request that an open child blocks leaves the boot pass its later steps: the manager's undelivered close
/// report reaches its parent. The close completes once the child closes.
#[tokio::test]
#[ignore = "integration"]
async fn blocked_close_leaves_the_boot_pass_its_later_steps() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let root = stack.node("root", None, TaskProfile::Manager, None).await?;
  let manager = stack.node("blocked-manager", Some(&root.id), TaskProfile::Manager, None).await?;
  let child = stack.node("open-child", Some(&manager.id), TaskProfile::Manager, None).await?;
  // The close report the crash window owed the parent. The reopen that seeds it leaves the manager open.
  seed_pending_report(&stack, &manager.id, &root.id).await?;
  stack.register(manager_turn(&manager.id, "owner-run", "2026-10-18T10:00:00Z")).await?;
  save_close_request(&stack, &manager.id, "archive-owner", "owner-run").await?;
  land_finish_alone(&stack, &manager.id, "owner-run").await?;

  let log = LogCapture::default();
  let _subscriber = log.install();
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert!(
    !log.text().contains("task_recovery_node_failed"),
    "the boot pass fails no node: {}",
    log.text()
  );
  assert_eq!(stack.store().task_state(&manager.id)?, "open");
  assert_eq!(
    child_reports(&stack, &root.id)?.len(),
    1,
    "the pass delivers the report past the blocked close"
  );

  stack.close(&child.id, "child-closed").await?;
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(
    stack.store().task_state(&manager.id)?,
    "archived",
    "the close completes once the child closes"
  );
  Ok(())
}

/// Writes `content` as the boot marker, then runs one boot pass over a closed worker and its open manager. The unreadable
/// marker reads as absent: both nodes get a full check, one `boot_recovery_marker_unreadable` line names the byte size
/// and `error_type`, and the clean pass rewrites the marker with the start time it ran under.
async fn assert_unreadable_boot_marker_reads_as_absent(
  content: &[u8],
  error_type: &str,
) -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  add_recovery_worker(
    &stack,
    "unreadable-worker",
    "run-unreadable",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  let marker_path = boot_marker_path(&stack);
  std::fs::create_dir_all(marker_path.parent().expect("boot marker has a parent directory"))?;
  std::fs::write(&marker_path, content)?;
  let log = LogCapture::default();
  let _subscriber = log.install();
  let before = UtcDateTime::now();
  let outcome = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await;
  let after = UtcDateTime::now();
  assert!(
    outcome.is_ok(),
    "{error_type}: the unreadable marker must not stop the pass: {outcome:?}"
  );
  let counters = outcome?;
  assert_eq!(
    (counters.full, counters.skipped),
    (2, 0),
    "{error_type}: every node gets a full check"
  );

  let logged = log.text();
  let unreadable: Vec<&str> =
    logged.lines().filter(|line| line.contains("boot_recovery_marker_unreadable")).collect();
  assert_eq!(unreadable.len(), 1, "{error_type}: one unreadable-marker line: {logged}");
  let fields: Vec<&str> = unreadable[0].split_whitespace().collect();
  let size = format!("size={}", content.len());
  assert!(
    fields.contains(&size.as_str()),
    "{error_type}: the line carries the byte size: {}",
    unreadable[0]
  );
  let error = format!("error_type=\"{error_type}\"");
  assert!(
    fields.contains(&error.as_str()),
    "{error_type}: the line names the exception: {}",
    unreadable[0]
  );

  let rewritten: Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
  let instant = UtcDateTime::parse(
    rewritten["pass_started_at"].as_str().expect("the clean pass rewrites the marker"),
  )?;
  assert!(
    before <= instant && instant <= after,
    "{error_type}: the rewritten marker holds the pass start: {rewritten}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_empty_boot_marker_reads_as_absent() -> anyhow::Result<()> {
  assert_unreadable_boot_marker_reads_as_absent(b"", "JSONDecodeError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_that_is_not_json_reads_as_absent() -> anyhow::Result<()> {
  assert_unreadable_boot_marker_reads_as_absent(b"not json", "JSONDecodeError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_that_is_not_an_object_reads_as_absent() -> anyhow::Result<()> {
  assert_unreadable_boot_marker_reads_as_absent(b"[]", "TypeError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_without_pass_started_at_reads_as_absent() -> anyhow::Result<()> {
  assert_unreadable_boot_marker_reads_as_absent(b"{}", "KeyError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_with_a_bad_timestamp_reads_as_absent() -> anyhow::Result<()> {
  assert_unreadable_boot_marker_reads_as_absent(br#"{"pass_started_at": "x"}"#, "ValueError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_with_a_non_string_timestamp_reads_as_absent() -> anyhow::Result<()> {
  // The marker reader reports a TypeError for a non-string timestamp.
  assert_unreadable_boot_marker_reads_as_absent(br#"{"pass_started_at": 5}"#, "TypeError").await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_boot_marker_that_is_not_utf8_reads_as_absent() -> anyhow::Result<()> {
  // The UnicodeDecodeError the marker reader reports before parsing.
  assert_unreadable_boot_marker_reads_as_absent(b"\xff\xfe{}", "UnicodeDecodeError").await
}

/// The marker of one boot's failed node, read back from the file.
fn marker_failed_sessions(stack: &Stack) -> anyhow::Result<Value> {
  let marker: Value = serde_json::from_slice(&std::fs::read(boot_marker_path(stack))?)?;
  Ok(marker.get("failed_sessions").cloned().unwrap_or(Value::Null))
}

/// The marker's nodes whose failure was an upstream refusal, read back from the file.
fn marker_refused_sessions(stack: &Stack) -> anyhow::Result<Value> {
  let marker: Value = serde_json::from_slice(&std::fs::read(boot_marker_path(stack))?)?;
  Ok(marker.get("refused_sessions").cloned().unwrap_or(Value::Null))
}

/// The log lines that name both the event and the session.
fn log_lines_naming(log: &LogCapture, event: &str, session_id: &str) -> usize {
  log.text().lines().filter(|line| line.contains(event) && line.contains(session_id)).count()
}

/// The gateway's answer to a resume or a node pass on a model with no deployment (the 12-03 triage rows 5 and 6).
const UPSTREAM_REFUSAL_TEXT: &str = "API Error: Request rejected (429) · No deployments available for selected model, \
  Try again in 5 seconds. Passed model=deepseek-flash. pre-call-checks=True, cooldown_list=[]";
/// A node pass failure that no gateway answered.
const SYNTHETIC_PASS_FAILURE: &str = "synthetic pass failure: the node's facts could not be read";

/// A boot whose node pass fails writes a marker that names that node and advances for the rest. The next boot takes the
/// failed node's full pass and skips the clean node on the marker's word. Once the node's pass succeeds, the marker a
/// clean boot writes names no failed node.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_node_pass_is_retried_at_the_next_boot_while_the_marker_advances_for_the_rest()
-> anyhow::Result<()> {
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let clean_worker = add_recovery_worker(
    &stack,
    "clean-worker",
    "run-clean",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  let first = stack.boot().await?;
  let first_marker = std::fs::read(boot_marker_path(&stack))?;
  assert!(first.marker.is_none(), "the first boot has no marker to read");
  backdate_durable_files(&stack, &clean_worker.id, Duration::from_secs(60))?;

  let root_manager = stack.node("report-manager", None, TaskProfile::Manager, None).await?;
  let failed_worker =
    stack.node("report-worker", Some(&root_manager.id), TaskProfile::Worker, None).await?;
  stack.queue_run(&failed_worker.id, "run-failed", RunKind::Work).await?;
  stack.record_terminal(&failed_worker.id, "run-failed", RunOutcomeKind::Failed).await?;
  let fault = write_faults::inject_chat_append_fault(
    stack.store(),
    event_types::CHILD_REPORT,
    &[root_manager.id.as_str()],
    1,
    libc::EACCES,
  );

  let failing = stack.boot().await?;
  assert!(fault.hits().contains(&Hit::Failed), "the report failed during the boot pass");
  assert!(log.text().contains("task_recovery_node_failed"), "the failed node pass is logged");
  assert_eq!(
    marker_failed_sessions(&stack)?,
    json!([failed_worker.id]),
    "the marker names the failed node and no other"
  );
  assert_ne!(
    std::fs::read(boot_marker_path(&stack))?,
    first_marker,
    "the marker advances past the first boot"
  );
  assert!(failing.skipped >= 1, "the clean worker is skipped on the marker's word: {failing:?}");

  let retried = stack.boot().await?;
  assert_eq!(
    retried.keep_reasons.get("failed_pass"),
    Some(&1),
    "the next boot retries the failed node: {retried:?}"
  );
  assert!(
    retried.skipped >= 1,
    "the clean worker stays skipped while the failed node is retried: {retried:?}"
  );
  assert_eq!(
    marker_failed_sessions(&stack)?,
    Value::Null,
    "a successful retry leaves no failed node in the marker"
  );
  Ok(())
}

/// A node whose pass fails on an upstream refusal takes no pass at the next boot, and that boot logs one skip. A node
/// that another error failed takes its full pass again. A manual retry clears the refusal; the marker then drops it.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_node_takes_no_second_pass_and_another_failure_still_does() -> anyhow::Result<()>
{
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("refusal-manager", None, TaskProfile::Manager, None).await?;
  let refused = stack.node("refused-worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  let failed = stack.node("failed-worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.adapter.inject_failure_for_test(&refused.id, Some(UPSTREAM_REFUSAL_TEXT));
  stack.adapter.inject_failure_for_test(&failed.id, Some(SYNTHETIC_PASS_FAILURE));

  stack.boot().await?;
  assert_eq!(
    marker_refused_sessions(&stack)?,
    json!([refused.id]),
    "the refusal is recorded, not a failed pass"
  );
  assert_eq!(
    marker_failed_sessions(&stack)?,
    json!([failed.id]),
    "the other failure is a failed pass"
  );
  assert_eq!(stack.adapter.injected_failure_hits_for_test(&refused.id), 1);

  let second = stack.boot().await?;
  assert_eq!(
    second.keep_reasons.get("failed_pass"),
    Some(&1),
    "only the other failure takes a full pass: {second:?}"
  );
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&refused.id),
    1,
    "the refused node's pass is not repeated"
  );
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&failed.id),
    2,
    "the other failure's pass runs again"
  );
  assert_eq!(
    log_lines_naming(&log, "task_recovery_refused_skip", &refused.id),
    1,
    "one skip event per boot"
  );
  assert_eq!(
    marker_refused_sessions(&stack)?,
    json!([refused.id]),
    "the refusal holds across the boot"
  );

  // The refusal holds while the marker names the node, even once its call would answer.
  stack.adapter.inject_failure_for_test(&refused.id, None);
  stack.adapter.inject_failure_for_test(&failed.id, None);
  stack.boot().await?;
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&refused.id),
    1,
    "no pass runs for the refused node"
  );
  assert_eq!(
    marker_failed_sessions(&stack)?,
    Value::Null,
    "the other failure's successful pass clears it"
  );

  stack.adapter.clear_upstream_refusal(&refused.id)?;
  assert_eq!(
    marker_refused_sessions(&stack)?,
    Value::Null,
    "a manual retry clears the refusal in the marker"
  );
  stack.boot().await?;
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&refused.id),
    1,
    "no injected failure is left to answer"
  );
  Ok(())
}

/// A resume after an upstream refusal does not repeat the refused call; the refusal is written through to the marker, a
/// later boot skips the node, and a manual retry clears the refusal so the next resume runs the call again.
#[tokio::test]
#[ignore = "integration"]
async fn a_resume_after_an_upstream_refusal_does_not_repeat_the_refused_call() -> anyhow::Result<()>
{
  let log = LogCapture::default();
  let _subscriber = log.install();
  let (stack, _manager_id, worker_id) = ending_worker(false, Vec::new()).await?;
  // The first boot writes the marker that the refusal writes through.
  stack.boot().await?;
  let run_id = "run-refused-resume";
  ending_run(&stack, &worker_id, run_id, Vec::new()).await?;
  stack.launch(&worker_id, run_id, DEAD_PID, DEAD_PID_START).await?;
  stack.adapter.inject_failure_for_test(&worker_id, Some(UPSTREAM_REFUSAL_TEXT));

  let first = stack.adapter.resume_run(&worker_id, run_id, None, ReattachHold::none()).await;
  let error = first.expect_err("the refused call fails the resume");
  assert!(format!("{error:#}").contains("Request rejected"), "{error:#}");
  assert_eq!(stack.adapter.injected_failure_hits_for_test(&worker_id), 1);
  assert_eq!(
    marker_refused_sessions(&stack)?,
    json!([worker_id]),
    "the refusal is written through to the marker"
  );

  stack.adapter.resume_run(&worker_id, run_id, None, ReattachHold::none()).await?;
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&worker_id),
    1,
    "the second resume repeats no call"
  );
  assert_eq!(
    log_lines_naming(&log, "task_resume_skipped_refused", &worker_id),
    1,
    "one skip event per resume"
  );

  stack.boot().await?;
  assert_eq!(
    stack.adapter.injected_failure_hits_for_test(&worker_id),
    1,
    "a later boot repeats no call either"
  );

  stack.adapter.clear_upstream_refusal(&worker_id)?;
  assert_eq!(
    marker_refused_sessions(&stack)?,
    Value::Null,
    "a manual retry clears the marker's refusal"
  );
  let retried = stack.adapter.resume_run(&worker_id, run_id, None, ReattachHold::none()).await;
  assert!(retried.is_err(), "the manual retry's resume runs the call again: {retried:?}");
  assert_eq!(stack.adapter.injected_failure_hits_for_test(&worker_id), 2);
  Ok(())
}

/// A later successful run takes a refused node out of the set, so the next boot does not skip it.
#[tokio::test]
#[ignore = "integration"]
async fn a_successful_run_clears_the_refusal() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("cleared-manager", None, TaskProfile::Manager, None).await?;
  let worker = stack.node("cleared-worker", Some(&manager.id), TaskProfile::Worker, None).await?;
  stack.adapter.inject_failure_for_test(&worker.id, Some(UPSTREAM_REFUSAL_TEXT));
  stack.boot().await?;
  assert_eq!(marker_refused_sessions(&stack)?, json!([worker.id]));

  stack.adapter.inject_failure_for_test(&worker.id, None);
  stack.queue_run(&worker.id, "run-later", RunKind::Work).await?;
  stack
    .dispatch
    .finish_run(&worker.id, "run-later", RunOutcome::new(RunOutcomeKind::Success))
    .await?;
  assert_eq!(marker_refused_sessions(&stack)?, Value::Null);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn breaking_each_skip_condition_alone_keeps_the_worker_in_full_recovery() -> anyhow::Result<()>
{
  for condition in [
    "state_open",
    "file_after_marker",
    "run_unended",
    "sequence_ref",
    "worktree_exists",
    "cold_read_failed",
  ] {
    let stack = Stack::start("exit 0").await?;
    let task = if condition == "cold_read_failed" {
      let page = stack.home.path().join("synthetic-page.html");
      std::fs::write(&page, "<html><body>synthetic</body></html>")?;
      Some(cold_read_spec(&page))
    } else {
      None
    };
    let worktree =
      (condition == "worktree_exists").then(|| stack.home.path().join("live-worktree"));
    if let Some(path) = &worktree {
      std::fs::create_dir(path)?;
    }
    let sequence_ref = (condition == "sequence_ref").then(|| SequenceRef {
      kind: "retry".to_string(),
      owner_ref: "synthetic-owner".to_string(),
      position: 0,
    });
    let worker = add_recovery_worker(
      &stack,
      "condition-worker",
      "run-condition",
      RecoveryWorkerOptions {
        task,
        outcome: (condition != "run_unended").then_some(if condition == "cold_read_failed" {
          RunOutcomeKind::Failed
        } else {
          RunOutcomeKind::Success
        }),
        sequence_ref,
        worktree_path: worktree.map(|path| path.display().to_string()),
        close: condition != "state_open",
      },
    )
    .await?;
    write_boot_marker(&stack, "2099-01-01T00:00:00+00:00")?;
    if condition == "file_after_marker" {
      let metadata = File::open(stack.store().metadata_path(&worker.id))?;
      metadata.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(4_102_444_800))?;
    }

    let counters = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
    assert_eq!(counters.skipped, 0, "{condition} must prevent this worker from being skipped");
    assert_eq!(
      counters.full, 2,
      "the open manager and the kept worker receive full checks: {condition}"
    );
    let expected_reason_count = if condition == "state_open" { 2 } else { 1 };
    assert_eq!(
      counters.keep_reasons.get(condition),
      Some(&expected_reason_count),
      "first blocker for {condition}"
    );
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn dangling_worktree_symlink_keeps_a_closed_worker_in_full_recovery() -> anyhow::Result<()> {
  // The probe reads the link itself, so a dangling symlink counts as an existing worktree.
  use std::os::unix::fs::symlink;

  let stack = Stack::start("exit 0").await?;
  let dangling = stack.home.path().join("missing-worktree");
  symlink(stack.home.path().join("absent-target"), &dangling)?;
  let worker = add_recovery_worker(
    &stack,
    "symlink-worker",
    "run-symlink",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      worktree_path: Some(dangling.display().to_string()),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  write_boot_marker(&stack, "2099-01-01T00:00:00+00:00")?;

  let counters = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(counters.full, 2);
  assert_eq!(counters.skipped, 0);
  assert_eq!(counters.keep_reasons.get("worktree_exists"), Some(&1));
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_path_under_a_regular_file_reads_as_absent_and_the_boot_pass_continues()
-> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let blocker = stack.home.path().join("regular-file");
  std::fs::write(&blocker, "synthetic")?;
  let under_file = blocker.join("worktree");
  assert!(!path_lexists(&under_file)?, "a path under a regular file is absent");
  let worker = add_recovery_worker(
    &stack,
    "enotdir-worker",
    "run-enotdir",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      worktree_path: Some(under_file.display().to_string()),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  write_boot_marker(&stack, "2099-01-01T00:00:00+00:00")?;
  let log = LogCapture::default();
  let _guard = log.install();

  let counters = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(counters.full, 1, "only the open manager gets a full check");
  assert_eq!(counters.skipped, 1, "the closed worker is skipped, as Python skips it");
  let logged = log.text();
  let warnings: Vec<&str> =
    logged.lines().filter(|line| line.contains("task_recovery_worktree_stat_failed")).collect();
  assert_eq!(warnings.len(), 1, "one warning for the unreadable path: {logged}");
  assert!(warnings[0].contains(&worker.id), "the warning names the session: {}", warnings[0]);
  assert!(
    warnings[0].contains(&under_file.display().to_string()),
    "the warning names the path: {}",
    warnings[0]
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn end_landing_retry_runs_the_full_node_pass_after_boot_skip() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  stack.adapter.set_landing_retry_interval(Duration::from_millis(20));
  let worker = add_recovery_worker(
    &stack,
    "retry-worker",
    "run-retry",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  write_boot_marker(&stack, "2099-01-01T00:00:00+00:00")?;
  let before = stack.adapter.reconcile_node_calls();
  let boot = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(boot.skipped, 1);
  assert_eq!(
    stack.adapter.reconcile_node_calls(),
    before + 1,
    "the boot pass checks only the open manager"
  );

  stack.adapter.start_landing_retry_for_test(&worker.id);
  settle_until(|| Ok(stack.adapter.reconcile_node_calls() == before + 2)).await?;
  settle_until(|| Ok(stack.adapter.landing_retry_nodes().is_empty())).await?;
  assert_eq!(
    stack.adapter.reconcile_node_calls(),
    before + 2,
    "the retry runs one full worker check"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn rust_reads_isoformat_marker_with_and_without_microseconds() -> anyhow::Result<()> {
  // The marker text that the boot pass reads and writes.
  for timestamp in ["2026-01-02T03:04:05+00:00", "2026-01-02T03:04:05.123456+00:00"] {
    let stack = Stack::start("exit 0").await?;
    std::fs::create_dir_all(stack.cfg.sessions_dir())?;
    write_boot_marker(&stack, timestamp)?;

    let counters = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
    assert_eq!(counters.marker.as_deref(), Some(timestamp));
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn fromisoformat_reads_the_rust_written_marker_instant() -> anyhow::Result<()> {
  // The marker text that the boot pass reads and writes.
  let stack = Stack::start("exit 0").await?;
  std::fs::create_dir_all(stack.cfg.sessions_dir())?;
  recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  let marker_path = boot_marker_path(&stack);
  let marker: Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
  let rust_instant =
    UtcDateTime::parse(marker["pass_started_at"].as_str().expect("marker has a pass start"))?;
  assert_eq!(recorded_marker_instant(&marker_path)?, rust_instant.to_isoformat_text());
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_done_logs_one_line_with_marker_and_skip_counters() -> anyhow::Result<()> {
  // One done line per pass.
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let worker = add_recovery_worker(
    &stack,
    "logged-worker",
    "run-logged",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;

  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  open_port_and_wait_for_done_lines(&stack, &log, 1).await?;
  backdate_durable_files(&stack, &worker.id, Duration::from_secs(2))?;
  recovery::recovery_step(Arc::clone(&stack.adapter)).await?;
  open_port_and_wait_for_done_lines(&stack, &log, 2).await?;
  let text = log.text();
  assert_eq!(text.matches("task_tree_recovery_done").count(), 2, "one done line per pass: {text}");
  assert!(text.contains("full=2"), "first pass counts the full checks: {text}");
  assert!(text.contains("skipped=0"), "first pass has no skips: {text}");
  assert!(text.contains("full=1"), "second pass checks the open manager: {text}");
  assert!(text.contains("skipped=1"), "second pass skips the closed worker: {text}");
  assert!(text.contains("marker="), "the log carries the marker used by the pass: {text}");
  assert!(text.contains("keep_reasons="), "the log carries each first blocker: {text}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn an_imported_chat_log_fails_its_node_pass_and_the_marker_names_it() -> anyhow::Result<()> {
  // The boot pass's cheap rule-out of a session whose history holds no task boundary.
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("chat-owner", None, TaskProfile::Manager, None).await?;
  let mut template: Value =
    serde_json::from_slice(&std::fs::read(stack.store().metadata_path(&manager.id))?)?;
  let session_id = "imported-chat";
  template["id"] = json!(session_id);
  let session_dir = stack.store().session_dir(session_id);
  std::fs::create_dir_all(charliebot_store::layout::data_dir(&session_dir))?;
  std::fs::write(
    charliebot_store::layout::metadata_path(&session_dir),
    serde_json::to_vec(&template)?,
  )?;
  std::fs::write(
    charliebot_store::layout::chat_events_path(&session_dir),
    "{\"id\": \"e1\", \"type\": \"user\", \"content\": \"hello from an imported chat\"}\n",
  )?;

  let counters = stack.boot().await?;
  assert_eq!(counters.nodes, 2, "the walk counts the imported chat as a node");
  assert_eq!(counters.full, 2, "both sessions reach a full check");
  let text = log.text();
  assert!(
    text.contains("task_recovery_node_failed"),
    "the imported chat fails its node pass: {text}"
  );
  assert!(text.contains(session_id), "the failure names the imported chat: {text}");
  assert!(
    text.contains("has no creation or import boundary; it is not a task-tree node"),
    "the failure keeps the node-absence error: {text}"
  );
  assert_eq!(
    marker_failed_sessions(&stack)?,
    json!([session_id]),
    "the marker names the failed node: {text}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_session_whose_probe_fails_fails_its_node_and_the_walk_goes_on() -> anyhow::Result<()> {
  // A node-absence probe that cannot read the session's files is a node failure like any other.
  let log = LogCapture::default();
  let _subscriber = log.install();
  let stack = Stack::start("exit 0").await?;
  let manager = stack.node("walk-owner", None, TaskProfile::Manager, None).await?;
  let mut template: Value =
    serde_json::from_slice(&std::fs::read(stack.store().metadata_path(&manager.id))?)?;
  let session_id = "unreadable-chat";
  template["id"] = json!(session_id);
  let session_dir = stack.store().session_dir(session_id);
  std::fs::create_dir_all(charliebot_store::layout::data_dir(&session_dir))?;
  std::fs::write(
    charliebot_store::layout::metadata_path(&session_dir),
    serde_json::to_vec(&template)?,
  )?;
  std::fs::write(
    charliebot_store::layout::chat_events_path(&session_dir),
    "{\"id\": \"e1\", \"type\": \"user\", \"content\": \"hello\"}\n",
  )?;
  // A runs path that is a file makes the probe's run-directory read fail.
  std::fs::write(charliebot_store::layout::runs_dir(&session_dir), "")?;

  let counters = stack.boot().await?;
  assert_eq!(counters.full, 2, "the walk still checks the node beside the unreadable session");
  let text = log.text();
  assert!(
    text.contains("task_recovery_node_failed"),
    "the probe failure is a node failure: {text}"
  );
  assert!(text.contains(session_id), "the failure names the unreadable session: {text}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn skipped_worker_warms_the_display_backend_without_a_full_check() -> anyhow::Result<()> {
  // The display warm-up of the boot pass.
  let stack = Stack::start("exit 0").await?;
  let worker = add_recovery_worker(
    &stack,
    "display-worker",
    "run-display",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  assert_eq!(stack.store().run_backend(&worker.id), None);
  write_boot_marker(&stack, "2099-01-01T00:00:00+00:00")?;

  let counters = recovery::reconcile_task_tree(&stack.features, &stack.adapter).await?;
  assert_eq!(counters.skipped, 1);
  assert_eq!(counters.full, 1, "the open manager still receives a full check");
  assert_eq!(stack.store().run_backend(&worker.id).as_deref(), Some(BACKEND_ID));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_proven_skip_fills_the_idle_verdict_and_a_later_run_write_misses() -> anyhow::Result<()> {
  // A node the walk proves idle gets its activity verdict filled before the port opens, so the
  // first task-tree read does not list its run records again.
  let stack = Stack::start("exit 0").await?;
  let worker = add_recovery_worker(
    &stack,
    "idle-worker",
    "run-idle",
    RecoveryWorkerOptions {
      outcome: Some(RunOutcomeKind::Success),
      close: true,
      ..RecoveryWorkerOptions::default()
    },
  )
  .await?;
  let manager_id = worker.task_parent_id.clone().context("the worker has a parent")?;
  // The open manager keeps a full check, and its queued run is never launched by recovery, so its
  // verdict keeps deriving: waiting, not the filled idle.
  stack.queue_run(&manager_id, "run-queued", RunKind::ManagerTurn).await?;

  stack.boot().await?;
  backdate_durable_files(&stack, &worker.id, Duration::from_secs(2))?;
  let counters = stack.boot().await?;
  assert_eq!(counters.skipped, 1, "the closed worker is skipped: {counters:?}");
  assert_eq!(counters.full, 1, "the open manager takes a full check: {counters:?}");

  // The fill answers the skipped node's activity without reading its run records.
  let reads = stack.store().run_record_read_count();
  assert_eq!(stack.store().task_tree_activity(&worker.id)?.work_state, "idle");
  assert_eq!(
    stack.store().run_record_read_count(),
    reads,
    "the filled verdict reads no run records"
  );
  assert_eq!(stack.store().task_tree_activity(&manager_id)?.work_state, "waiting");

  // Every row of the root page and of the manager's page is the same with the fill and after a
  // derivation. A run-record write moves the pages' generation, so the next page re-derives the
  // dropped verdict from the run records.
  let pages = |stack: &Stack| -> anyhow::Result<_> {
    let snapshot = stack.store().task_tree_snapshot()?;
    let root = stack.store().task_tree_page(&snapshot, None, true, None, 100)?.rows;
    let children =
      stack.store().task_tree_page(&snapshot, Some(manager_id.as_str()), true, None, 100)?.rows;
    Ok((root, children))
  };
  let filled = pages(&stack)?;
  assert!(filled.1.iter().any(|row| row.session_id == worker.id), "the worker has a row");
  stack.store().invalidate_cache(&worker.id);
  stack.queue_run(&manager_id, "run-queued", RunKind::ManagerTurn).await?;
  let derived = pages(&stack)?;
  assert!(
    stack.store().run_record_read_count() > reads,
    "the dropped fill re-derives from the run records"
  );
  assert_eq!(derived, filled, "the fill and the derivation return the same pages");

  // A fresh boot fills again. Reopening the task and then launching a run on it both show in its
  // row at once.
  stack.boot().await?;
  let worker_row = |stack: &Stack| -> anyhow::Result<_> {
    let rows = pages(stack)?.1;
    rows.iter().find(|row| row.session_id == worker.id).cloned().context("the worker has a row")
  };
  assert_eq!(worker_row(&stack)?.task_state, "completed");
  reopen_by_user(&stack, &worker.id, "reopen-after-fill").await?;
  assert_ne!(worker_row(&stack)?.task_state, "completed");
  stack.queue_run(&worker.id, "run-late", RunKind::Work).await?;
  let mut live = Command::new("/bin/sleep").arg("30").process_group(0).spawn()?;
  let pid_start =
    identity::pin_process_identity(live.id()).pid_start.context("the live process has a stat")?;
  stack.launch(&worker.id, "run-late", live.id(), &pid_start).await?;
  assert_eq!(stack.store().task_tree_activity(&worker.id)?.work_state, "running");
  assert_eq!(worker_row(&stack)?.work_state, "running");
  live.kill()?;
  live.wait()?;
  Ok(())
}

/// The bytes of one counter on the captured `task_tree_recovery_phases` line.
fn phase_count(log: &LogCapture, key: &str) -> u64 {
  let text = log.text();
  let pattern = format!("{key}=");
  let start = text.find(&pattern).unwrap_or_else(|| panic!("no {key} on the phase line: {text}"));
  text[start + pattern.len()..]
    .split(|character: char| !character.is_ascii_digit())
    .next()
    .unwrap()
    .parse()
    .unwrap()
}

/// One boot on `home`, with its counters and the log of the boot's own thread.
async fn boot_on(home: Arc<TempDir>) -> anyhow::Result<(Stack, PassCounters, LogCapture)> {
  let stack = Stack::start_on_home(
    Arc::clone(&home),
    vec![script_option(BACKEND_ID, "exit 0")],
    vec![BACKEND_ID.to_string()],
  )
  .await?;
  let log = LogCapture::default();
  let counters = {
    let _capture = log.install();
    stack.boot().await?
  };
  Ok((stack, counters, log))
}

/// A boot after a clean boot reads only the bytes appended past each session's fact checkpoint, and lands the same
/// recovery; a torn or missing checkpoint falls back to the whole-log scan and lands that recovery too.
#[tokio::test]
#[ignore = "integration"]
async fn a_boot_reads_only_the_bytes_past_a_matching_fact_checkpoint() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let (first, _counters, _log) = boot_on(Arc::clone(&home)).await?;
  let manager = first.node("manager", None, TaskProfile::Manager, None).await?;
  let checkpoint = first.store().fact_checkpoint_path(&manager.id);
  let (_, _, _) = boot_on(Arc::clone(&home)).await?;
  assert!(checkpoint.is_file(), "the boot wrote {}'s fact checkpoint", manager.id);

  first
    .store()
    .append_chat_event(&manager.id, json!({"id": "note", "type": "command_lifecycle"}))
    .await?;
  let appended_log = std::fs::metadata(first.store().chat_events_path(&manager.id))?.len();
  let (_, matching, matching_log) = boot_on(Arc::clone(&home)).await?;
  assert!(
    phase_count(&matching_log, "fact_scan_checkpoint_bytes") > 0,
    "the boot read a checkpoint"
  );
  assert!(
    phase_count(&matching_log, "fact_scan_bytes") < appended_log,
    "the boot folded only the appended bytes, not the whole log"
  );
  assert!(!matching_log.text().contains("task_recovery_node_failed"), "{}", matching_log.text());

  std::fs::write(&checkpoint, b"{\"version\": 1, \"archived\": 0")?;
  let (_, torn, torn_log) = boot_on(Arc::clone(&home)).await?;
  assert_eq!(
    phase_count(&torn_log, "fact_scan_checkpoint_bytes"),
    0,
    "a torn checkpoint is not read"
  );
  assert!(
    phase_count(&torn_log, "fact_scan_bytes") >= appended_log,
    "a torn checkpoint scans the log whole"
  );

  std::fs::remove_file(&checkpoint)?;
  let (_, missing, missing_log) = boot_on(Arc::clone(&home)).await?;
  assert_eq!(phase_count(&missing_log, "fact_scan_checkpoint_bytes"), 0, "no checkpoint is read");
  assert!(
    phase_count(&missing_log, "fact_scan_bytes") >= appended_log,
    "no checkpoint scans the log whole"
  );

  for (label, counters) in [("torn", &torn), ("missing", &missing)] {
    assert_eq!(
      (counters.nodes, counters.full, counters.skipped, &counters.keep_reasons),
      (matching.nodes, matching.full, matching.skipped, &matching.keep_reasons),
      "the {label}-checkpoint recovery summary equals the matching checkpoint's"
    );
  }
  Ok(())
}

/// The launched run of a manager node. A stop request holds it, and no process is alive for it.
const LAUNCHED_RUN: &str = "run-copied-launched";
/// The finished work run of a worker node. A boot that starts its review would register a review run.
const FINISHED_RUN: &str = "run-copied-finished";
/// The reviewer backend of the review stack: its id differs from the worker backend's, so a review selects it.
const REVIEWER_ID: &str = "fake-reviewer";

/// A stack whose worker and reviewer backends are both scripted, so a boot can start the review that a finished work
/// run owes.
async fn review_stack() -> anyhow::Result<Stack> {
  let options = vec![script_option(BACKEND_ID, "exit 0"), script_option(REVIEWER_ID, "exit 0")];
  Stack::start_with(options, vec![BACKEND_ID.to_string(), REVIEWER_ID.to_string()]).await
}

/// Two nodes for a boot: a manager whose launched run has no process and holds a stop request, and a worker whose
/// finished work run owes a review. Returns the manager and worker ids.
async fn launched_and_finished_nodes(
  stack: &Stack,
  repo: &SyntheticRepo,
) -> anyhow::Result<(String, String)> {
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let launched = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    pid: Some(DEAD_PID),
    pid_start: Some(DEAD_PID_START.to_string()),
    ..synthetic_run(&manager.id, LAUNCHED_RUN, RunKind::ManagerTurn)
  };
  stack.register(launched).await?;
  let stored = stack
    .store()
    .read_run_sync(&manager.id, LAUNCHED_RUN)?
    .context("the launched run is recorded")?;
  assert_eq!(
    stored.charliebot_home.as_deref(),
    stack.cfg.charliebot_home.to_str(),
    "a registered run names the home that registered it"
  );
  {
    let guard = stack.store().control_lock().await;
    stack
      .store()
      .append_stop_request_locked(&guard, &manager.id, LAUNCHED_RUN, "stop-launched")
      .await?;
  }
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(implement_spec(&repo.repo))).await?;
  let (branch, worktree_dir) = worktree(repo, stack, &worker.id, FINISHED_RUN)?;
  let finished = RunRecord {
    backend: Some(BACKEND_ID.to_string()),
    model: Some(format!("{BACKEND_ID}-model")),
    repo_path: Some(repo.repo.display().to_string()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch),
    worktree_path: Some(worktree_dir.display().to_string()),
    ..synthetic_run(&worker.id, FINISHED_RUN, RunKind::Work)
  };
  stack.register(finished).await?;
  {
    let guard = stack.store().control_lock().await;
    stack
      .store()
      .record_finish_locked(
        guard,
        &worker.id,
        FINISHED_RUN,
        RunOutcome::new(RunOutcomeKind::Success),
      )
      .await?;
  }
  Ok((manager.id, worker.id))
}

/// Rewrites one run record's stored `charliebot_home`, as a copied session store carries it. `home` names the home that
/// launched the run; `None` removes the stamp, as a record written before the stamp existed lacks it.
fn restamp_run_home(
  store: &Store,
  session_id: &str,
  run_id: &str,
  home: Option<&str>,
) -> anyhow::Result<()> {
  let mut run = store.read_run_sync(session_id, run_id)?.context("the run record exists")?;
  run.charliebot_home = home.map(str::to_string);
  std::fs::write(store.run_metadata_path(session_id, run_id), run_records::run_record_text(&run))?;
  Ok(())
}

/// A copied store booted on a home that did not launch its runs leaves them as they are: no outcome lands on the
/// launched run, no review starts for the finished work run, and each skipped run is logged once, however many boots
/// meet it.
#[tokio::test]
#[ignore = "integration"]
async fn a_boot_on_another_home_leaves_the_runs_it_did_not_launch_untouched() -> anyhow::Result<()>
{
  let stack = review_stack().await?;
  let repo = SyntheticRepo::create()?;
  let (manager, worker) = launched_and_finished_nodes(&stack, &repo).await?;
  let other = tempfile::tempdir()?;
  let other_home = other.path().display().to_string();
  restamp_run_home(stack.store(), &manager, LAUNCHED_RUN, Some(&other_home))?;
  restamp_run_home(stack.store(), &worker, FINISHED_RUN, Some(&other_home))?;
  stack.dispatch.set_executor(None);
  stack
    .dispatch
    .admit_input(&worker, event_types::USER, "unanswered before boot", "user", json!({}))
    .await?;
  stack.dispatch.set_executor(Some(stack.adapter.clone()));
  let runs_before = stack.run_records(&worker)?.len();
  let log = LogCapture::default();
  let _guard = log.install();

  stack.boot().await?;
  stack.boot().await?;

  let events = stack.run_events(&manager)?;
  assert_eq!(
    run_records::terminal_outcome(&events, LAUNCHED_RUN)?,
    None,
    "no outcome lands on a copied run"
  );
  assert_eq!(stack.run_records(&worker)?.len(), runs_before, "no review starts for a copied run");
  assert_eq!(stack.dispatch.pending_inputs(&worker)?.len(), 1);
  let text = log.text();
  let skipped: Vec<&str> =
    text.lines().filter(|line| line.contains("task_recovery_foreign_run")).collect();
  assert_eq!(skipped.len(), 2, "each skipped run is logged once: {skipped:?}");
  let passes: Vec<&str> =
    text.lines().filter(|line| line.contains("task_tree_recovery_done")).collect();
  assert_eq!(passes.len(), 2, "one done line per boot: {passes:?}");
  assert!(
    passes.iter().all(|line| line.contains("foreign_runs=2")),
    "each boot counts the two copied runs: {passes:?}"
  );
  assert!(
    skipped.iter().any(|line| line.contains(&manager) && line.contains(LAUNCHED_RUN)),
    "the log names the launched run's session and run: {skipped:?}"
  );
  assert!(
    skipped.iter().any(|line| line.contains(&worker) && line.contains(FINISHED_RUN)),
    "the log names the finished run's session and run: {skipped:?}"
  );
  Ok(())
}

/// A boot over runs that this home launched, or over records written before the home stamp existed, recovers as before:
/// the launched run's stop lands and the finished work run starts its review. Neither skips a run.
async fn boot_recovers_as_before(unstamp: bool) -> anyhow::Result<()> {
  let stack = review_stack().await?;
  let repo = SyntheticRepo::create()?;
  let (manager, worker) = launched_and_finished_nodes(&stack, &repo).await?;
  if unstamp {
    restamp_run_home(stack.store(), &manager, LAUNCHED_RUN, None)?;
    restamp_run_home(stack.store(), &worker, FINISHED_RUN, None)?;
  }
  let runs_before = stack.run_records(&worker)?.len();
  let log = LogCapture::default();
  let _guard = log.install();

  stack.boot().await?;

  let events = stack.run_events(&manager)?;
  assert_eq!(
    run_records::terminal_outcome(&events, LAUNCHED_RUN)?,
    Some(RunOutcomeKind::Interrupted)
  );
  assert!(stack.run_records(&worker)?.len() > runs_before, "the finished work run's review starts");
  assert!(!log.text().contains("task_recovery_foreign_run"), "no run of this home is skipped");
  Ok(())
}

/// A run this home launched recovers as before.
#[tokio::test]
#[ignore = "integration"]
async fn a_boot_recovers_a_run_this_home_launched_as_before() -> anyhow::Result<()> {
  boot_recovers_as_before(false).await
}

/// A record written before the home stamp existed belongs to the home that reads it, so it recovers as before.
#[tokio::test]
#[ignore = "integration"]
async fn a_boot_recovers_a_record_without_a_home_stamp_as_before() -> anyhow::Result<()> {
  boot_recovers_as_before(true).await
}

#[tokio::test]
#[ignore = "integration"]
async fn closed_conditions_checks_leave_parent_history_alone() -> anyhow::Result<()> {
  let stack = Stack::start("exit 0").await?;
  let store = stack.store();
  let parent = stack.node("manager", None, TaskProfile::Manager, None).await?;
  for name in ["first", "second"] {
    let child = stack.node(name, Some(&parent.id), TaskProfile::Worker, None).await?;
    let id = &child.id;
    stack.register(queued_run(id, "work", RunKind::Work)).await?;
    stack.record_terminal(id, "work", RunOutcomeKind::Success).await?;
    stack
      .register(RunRecord {
        review_of_run_id: Some("work".into()),
        ..queued_run(id, "check", RunKind::ConditionsCheck)
      })
      .await?;
    stack.record_terminal(id, "check", RunOutcomeKind::Success).await?;
    stack.close(id, "auto:work").await?;
  }

  // The first child would read the parent log and the second would clone its cached events.
  store.clear_chat_events_cache(&parent.id);
  let before = store.history_work();
  let counters = stack.boot().await?;
  let after = store.history_work();
  assert_eq!(counters.followups, 4);
  assert_eq!(after.file_read_bytes, before.file_read_bytes);
  assert_eq!(after.owned_event_clones, before.owned_event_clones);
  Ok(())
}
