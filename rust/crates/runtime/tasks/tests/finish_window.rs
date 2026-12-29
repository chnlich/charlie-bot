//! A run finish waits for its fsync with the control lock free. In that window the `run_finished` fact is readable while
//! the run record has no end. One case for each reader that decides on both, and the writes a server can die between.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_store::CompactValue;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{self, RunKind, RunOutcome, RunOutcomeKind, RunRecord};
use charliebot_store::write_faults::{self, SyncHold};
use charliebot_tasks::chat_cancel;
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_ID, Scripts, Stack, result_script, script_run_spec, settle_until,
};
use serde_json::{Map, Value, json};

/// A pid no process has, so a launch recorded on it reads as dead.
const DEAD_PID: u32 = 4_194_303;
const RUN: &str = "run-a";

/// A manager, its worker, and the worker's launched run holding one claimed input.
struct Fixture {
  stack: Arc<Stack>,
  manager: String,
  worker: String,
}

async fn launched(stack: Stack) -> anyhow::Result<Fixture> {
  let (manager, worker, _) = launched_worker(&stack).await?;
  Ok(Fixture { stack: Arc::new(stack), manager, worker })
}

/// A new manager and worker, the worker's run launched on a dead pid with the input it claims.
async fn launched_worker(stack: &Stack) -> anyhow::Result<(String, String, String)> {
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?.id;
  let worker =
    stack.node("worker", Some(&manager), TaskProfile::Worker, Some(script_run_spec())).await?.id;
  let input = admit(stack, &worker).await?;
  stack.queue_run(&worker, RUN, RunKind::Work).await?;
  stack.claim(&worker, RUN).await?;
  stack.launch(&worker, RUN, DEAD_PID, "synthetic").await?;
  Ok((manager, worker, input))
}

async fn admit(stack: &Stack, session_id: &str) -> anyhow::Result<String> {
  stack.dispatch.admit_input(session_id, event_types::USER, "Do it.", "user", json!({})).await?;
  let pending = stack.dispatch.all_pending_inputs(session_id)?;
  let id = pending.last().and_then(|event| event.get("id").and_then(CompactValue::as_str));
  Ok(id.expect("the admitted input is pending").to_string())
}

fn record(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<RunRecord> {
  Ok(stack.store().read_run_sync(session_id, run_id)?.expect("the run is recorded"))
}

/// Poll until `condition` holds. The bound only ends a hung test.
async fn until(condition: impl Fn() -> bool) {
  let poll = async {
    while !condition() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  };
  tokio::time::timeout(Duration::from_secs(120), poll).await.expect("the condition holds");
}

/// Run a reader that needs the run record: it waits for the finish, which goes on once the reader waits.
async fn waits_for_the_record<T>(
  stack: &Stack,
  worker: &str,
  hold: SyncHold,
  reader: impl Future<Output = T>,
) -> T {
  tokio::pin!(reader);
  tokio::select! {
    _ = &mut reader => panic!("the reader answered before the record"),
    () = until(|| write_faults::run_lock_waited(stack.store(), worker, RUN)) => {}
  }
  drop(hold);
  reader.await
}

/// Start the finish of the worker's run with its log's fsync held, and return once its fact shows. The record follows
/// the fsync, so it does not show until the hold drops.
async fn finishing(
  fixture: &Fixture,
  kind: RunOutcomeKind,
  exit_code: i32,
) -> anyhow::Result<(SyncHold, tokio::task::JoinHandle<()>)> {
  let (stack, worker) = (&fixture.stack, fixture.worker.clone());
  let store = stack.store();
  if kind == RunOutcomeKind::Success {
    let run_dir = store.run_dir(&worker, RUN);
    std::fs::create_dir_all(&run_dir)?;
    let result = json!({"type": "result", "result": "Synthetic run conclusion."});
    std::fs::write(run_dir.join(run_records::RUN_EVENTS_NAME), format!("{result}\n"))?;
  }
  let hold = write_faults::hold_append_syncs(store, &store.chat_events_path(&worker));
  let features = Arc::clone(&stack.features);
  let session_id = worker.clone();
  let finish = tokio::spawn(async move {
    let mut outcome = RunOutcome::new(kind);
    outcome.exit_code = Some(exit_code);
    features.store.record_finish(&session_id, RUN, outcome).await.expect("the finish");
  });
  until(|| hold.reached() && store.control_lock_holder().is_none()).await;
  assert!(store.run_has_terminal_outcome(&worker, RUN)?, "the fact shows");
  assert!(record(stack, &worker, RUN)?.ended_at.is_none(), "the record follows the fact");
  Ok((hold, finish))
}

async fn window(
  kind: RunOutcomeKind,
) -> anyhow::Result<(Fixture, SyncHold, tokio::task::JoinHandle<()>)> {
  let fixture = launched(Stack::start("exit 0").await?).await?;
  let (hold, finish) =
    finishing(&fixture, kind, i32::from(kind != RunOutcomeKind::Success)).await?;
  Ok((fixture, hold, finish))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn the_archive_gate_waits_for_the_record() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Failed).await?;
  let (stack, worker) = (&fixture.stack, &fixture.worker);
  let blockers = stack.store().run_blockers(worker)?;
  assert_eq!(blockers[0].reason, "run run-a is finishing");
  let archive =
    stack.completion.archive_subtree(worker, None, "done", &[], &[], &ArchiveAuthority::Operator);
  waits_for_the_record(stack, worker, hold, archive).await?;
  assert!(record(stack, worker, RUN)?.ended_at.is_some());
  Ok(finish.await?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn completion_after_a_run_waits_for_the_record() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Success).await?;
  let (stack, worker) = (&fixture.stack, &fixture.worker);
  let completion = stack.completion.after_run_finished(worker, RUN);
  waits_for_the_record(stack, worker, hold, completion).await?;
  assert!(record(stack, worker, RUN)?.ended_at.is_some());
  Ok(finish.await?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn the_parent_report_of_a_finishing_run_covers_it() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Success).await?;
  let (stack, worker) = (&fixture.stack, &fixture.worker);
  let completion = stack.completion.after_run_finished(worker, RUN);
  waits_for_the_record(stack, worker, hold, completion).await?;
  let reports = stack.child_reports(&fixture.manager)?;
  assert_eq!(reports.len(), 1);
  assert!(reports[0].to_string().contains(RUN), "{}", reports[0]);
  Ok(finish.await?)
}

/// The wake of the parent reads which children still run from the facts alone: the finishing child counts as ended.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_finishing_child_does_not_hold_the_parents_wake() -> anyhow::Result<()> {
  let fixture = launched(Stack::start("exit 0").await?).await?;
  let stack = &fixture.stack;
  let other = stack
    .node("other", Some(&fixture.manager), TaskProfile::Worker, Some(script_run_spec()))
    .await?;
  let source = stack.dispatch.report_source_event(&other.id, "worker")?;
  let (_, created) = stack
    .dispatch
    .deliver_child_report(&other.id, source, "completed", "other", None, Some(&fixture.manager))
    .await?;
  assert!(created);
  let (hold, finish) = finishing(&fixture, RunOutcomeKind::Failed, 1).await?;

  let wake = tokio::spawn({
    let (dispatch, manager) = (Arc::clone(&stack.dispatch), fixture.manager.clone());
    async move { dispatch.dispatch_pending(&manager).await }
  });
  until(|| !stack.run_records(&fixture.manager).expect("the runs read").is_empty()).await;
  assert!(record(stack, &fixture.worker, RUN)?.ended_at.is_none(), "reserved before the record");
  drop(hold);
  let decision = wake.await??;
  assert_eq!(decision["launch"], true, "{decision}");
  Ok(finish.await?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_chat_cancel_waits_for_the_record_and_finds_no_live_run() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Success).await?;
  let (stack, worker) = (&fixture.stack, &fixture.worker);
  let cancel = chat_cancel::stop_live_runs(&stack.features, worker);
  assert_eq!(waits_for_the_record(stack, worker, hold, cancel).await?, 0);
  assert!(record(stack, worker, RUN)?.ended_at.is_some());
  Ok(finish.await?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_finishing_runs_inputs_stay_claimed_and_start_no_second_run() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Failed).await?;
  let stack = &fixture.stack;
  assert!(stack.dispatch.all_pending_inputs(&fixture.worker)?.is_empty(), "pending inputs");
  let decision = stack.dispatch.dispatch_pending(&fixture.worker).await?;
  assert_eq!(decision["launch"], false, "the turn reservation: {decision}");
  assert_eq!(stack.run_records(&fixture.worker)?.len(), 1);
  drop(hold);
  Ok(finish.await?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_recovery_pass_during_a_finish_records_nothing_twice() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Failed).await?;
  let store = fixture.stack.store();
  let path = store.chat_events_path(&fixture.worker);
  let waits = write_faults::queued_sync_waits(store, &path);
  let pass = tokio::spawn({
    let (stack, worker) = (Arc::clone(&fixture.stack), fixture.worker.clone());
    async move { stack.node_pass(&worker).await }
  });
  // The pass has read the run by the time it waits for the disk itself.
  until(|| write_faults::queued_sync_waits(store, &path) > waits).await;
  assert!(!pass.is_finished(), "the pass waits for the fsync");
  drop(hold);
  pass.await??;
  finish.await?;
  let ends = fixture
    .stack
    .run_event_values(&fixture.worker)?
    .iter()
    .filter(|event| event["type"] == event_types::RUN_FINISHED)
    .count();
  assert_eq!(ends, 1);
  assert_eq!(record(&fixture.stack, &fixture.worker, RUN)?.exit_code, Some(1));
  Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn the_pages_run_state_is_the_same_before_and_after_the_record() -> anyhow::Result<()> {
  let (fixture, hold, finish) = window(RunOutcomeKind::Failed).await?;
  let state = || fixture.stack.store().run_display_state(&fixture.worker, RUN);
  let during = state()?;
  drop(hold);
  finish.await?;
  assert_eq!(during, state()?);
  Ok(())
}

/// The writes of a run's end and of its launch, in order. The server dies before the named one; after the restart the
/// input is answered or pending exactly once and no run id has started a second agent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_server_that_dies_between_two_writes_loses_no_input_and_starts_no_agent_twice()
-> anyhow::Result<()> {
  for (profile, cut) in [
    (TaskProfile::Worker, "finish: the run_finished fact"),
    (TaskProfile::Worker, "finish: the run record"),
    (TaskProfile::Worker, "finish: the conclusion"),
    (TaskProfile::Worker, "finish: the parent report"),
    (TaskProfile::Manager, "turn end: master_done"),
    (TaskProfile::Manager, "turn end: the run_finished fact"),
    (TaskProfile::Manager, "turn end: the run record"),
    (TaskProfile::Worker, "launch: the claim"),
    (TaskProfile::Worker, "launch: the launch record"),
    (TaskProfile::Worker, "launch: the follow of the process"),
  ] {
    let scripts =
      Scripts::new(vec![result_script("done"), result_script("done"), result_script("done")]);
    let options = vec![scripts.option(BACKEND_ID, recovery_type())];
    let pool = vec![BACKEND_ID.to_string()];
    let stack = Stack::start_with(options.clone(), pool.clone()).await?;
    std::fs::write(
      stack.cfg.credentials_file(),
      "charliebot:\n  access_key: synthetic-access-key\n",
    )?;
    let (session, input) = cut_at(&stack, profile, cut).await?;
    let home = Arc::clone(&stack.home);
    drop(stack);

    let next = Stack::start_on_home(home, options, pool).await?;
    next.boot().await?;
    // Every session: the worker's report starts a turn of its manager, on the same scripts.
    settle_until(|| {
      for (session_id, run) in next.store().list_all_run_records_sync()? {
        if !next.store().run_has_terminal_outcome(&session_id, &run.id)? {
          return Ok(false);
        }
      }
      Ok(true)
    })
    .await?;

    // Answered or in hand: the one run that claims it. Else pending.
    let pending = next
      .dispatch
      .all_pending_inputs(&session)?
      .iter()
      .filter(|event| event.get("id").and_then(CompactValue::as_str) == Some(input.as_str()))
      .count();
    let runs = next.run_records(&session)?;
    let claims = runs.iter().filter(|run| run.input_event_ids.contains(&input)).count();
    assert_eq!(claims + pending, 1, "{cut}: claims {claims}, pending {pending}");
    let all = next.store().list_all_run_records_sync()?;
    let started = all.iter().filter(|(_, run)| run.pid.is_some_and(|pid| pid != DEAD_PID)).count();
    assert_eq!(scripts.builds().len(), started, "{cut}: one agent for each run it launched");
  }
  Ok(())
}

fn recovery_type() -> &'static str {
  charliebot_tasks::test_support::recovery_support::BACKEND_TYPE
}

/// Run one session up to the named write and stop before it. Returns the session and its admitted input.
async fn cut_at(
  stack: &Stack,
  profile: TaskProfile,
  cut: &str,
) -> anyhow::Result<(String, String)> {
  let store = stack.store();
  if profile == TaskProfile::Manager {
    let session = stack.node("turn", None, TaskProfile::Manager, None).await?;
    let input = admit(stack, &session.id).await?;
    stack.queue_run(&session.id, RUN, RunKind::ManagerTurn).await?;
    stack.claim(&session.id, RUN).await?;
    stack.launch(&session.id, RUN, DEAD_PID, "synthetic").await?;
    let persist: charliebot_tasks::master_state::PersistAndBroadcastFn = {
      let features = Arc::clone(&stack.features);
      Arc::new(move |session_id: String, event: Value| {
        let features = Arc::clone(&features);
        Box::pin(async move {
          features.store.append_chat_event(&session_id, event).await?;
          Ok(())
        })
      })
    };
    let option = stack.features.config.get()?.backends.options[0].clone();
    let recorder = stack.adapter.manager_finish_recorder(
      &session,
      RUN,
      &option,
      "raw-log.jsonl".into(),
      None,
      persist,
    );
    let _fault = match cut {
      "turn end: master_done" => Some(write_faults::inject_chat_append_fault(
        store,
        event_types::MASTER_DONE,
        &[&session.id],
        1,
        libc::EIO,
      )),
      "turn end: the run_finished fact" => Some(write_faults::inject_chat_append_fault(
        store,
        event_types::RUN_FINISHED,
        &[&session.id],
        1,
        libc::EIO,
      )),
      _ => Some(write_faults::inject_run_record_write_fault(store, true, 1, libc::EIO)),
    };
    let done = json!({"type": "master_done", "run_id": RUN});
    assert!(recorder(None, 0, Map::new(), done, None).await.is_err(), "{cut}");
    return Ok((session.id, input));
  }

  if cut.starts_with("launch") {
    let session = stack.node("launch", None, TaskProfile::Worker, Some(script_run_spec())).await?;
    let input = admit(stack, &session.id).await?;
    stack.queue_run(&session.id, RUN, RunKind::Work).await?;
    if cut != "launch: the claim" {
      stack.claim(&session.id, RUN).await?;
    }
    if cut == "launch: the follow of the process" {
      stack.launch(&session.id, RUN, DEAD_PID, "synthetic").await?;
    }
    return Ok((session.id, input));
  }

  let (_, worker, input) = launched_worker(stack).await?;
  if cut == "finish: the parent report" {
    stack.record_terminal(&worker, RUN, RunOutcomeKind::Failed).await?;
    return Ok((worker, input));
  }
  let _fault = match cut {
    "finish: the run_finished fact" => Some(write_faults::inject_chat_append_fault(
      store,
      event_types::RUN_FINISHED,
      &[&worker],
      1,
      libc::EIO,
    )),
    "finish: the run record" => {
      Some(write_faults::inject_run_record_write_fault(store, true, 1, libc::EIO))
    }
    _ => {
      // A directory where the conclusion goes refuses its write.
      std::fs::create_dir_all(store.run_dir(&worker, RUN).join("conclusion.md"))?;
      None
    }
  };
  let outcome = RunOutcome::new(RunOutcomeKind::Failed);
  assert!(store.record_finish(&worker, RUN, outcome).await.is_err(), "{cut}");
  Ok((worker, input))
}
