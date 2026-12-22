//! A stop that SIGTERM begins: the server's monitor cancels the startup stop and runs no let-go, so no launch starts
//! after the cancel, and the live runs stay alive for the next boot to reattach.

use super::*;

/// A dispatch that comes after the stop began launches nothing: no run is registered and the task stays open. The next
/// start's dispatch launches the pending input once.
#[test]
#[ignore = "integration"]
fn a_dispatch_pending_at_a_sigterm_starts_no_run_and_the_next_boot_launches_it_once()
-> anyhow::Result<()> {
  let runtime = server_runtime()?;
  let admitted = runtime.block_on(admitted_worker(
    BACKEND_TYPE,
    &result_script("never runs"),
    script_run_spec(),
  ))?;
  admitted.stack.features.services.startup_stop.cancel();
  let decision = runtime.block_on(admitted.stack.dispatch.dispatch_pending(&admitted.worker_id))?;
  assert_eq!(
    decision["launch"], false,
    "a dispatch after the stop began launches nothing: {decision}"
  );
  assert!(
    admitted.stack.run_records(&admitted.worker_id)?.is_empty(),
    "no run is registered after the stop began"
  );
  assert_eq!(admitted.stack.store().task_state(&admitted.worker_id)?, "open");
  drop(runtime);

  server_runtime()?.block_on(async {
    let guard = ProcessGroupGuard::new();
    let scripts =
      Scripts::new(vec![result_script("launched at the next boot"), result_script("report noted")]);
    let next = Stack::start_on_home(
      Arc::clone(&admitted.stack.home),
      vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
      vec![BACKEND_ID.to_string()],
    )
    .await?;
    next.boot().await?;
    settle_until(|| Ok(next.run_records(&admitted.worker_id)?.len() == 1)).await?;
    let runs = next.run_records(&admitted.worker_id)?;
    assert_eq!(
      wait_for_run(&next, &guard, &admitted.worker_id, &runs[0].id).await?,
      RunOutcomeKind::Success
    );
    assert_eq!(
      next.run_records(&admitted.worker_id)?.len(),
      1,
      "the next start launches the pending input once"
    );
    anyhow::Ok(())
  })
}

/// A live run goes on through a SIGTERM stop: the stop cancels the startup gate and runs no let-go, so the agent keeps
/// running, its run records no end, and the run settles its own result once the agent finishes. The reattach across a
/// real restart is proven by the server's process-level stop test, since the runtime's teardown here would end the
/// launch, which a SIGTERM never does (the process dies by the raised signal).
#[test]
#[ignore = "integration"]
fn a_live_run_goes_on_through_a_sigterm_stop_and_settles_its_result() -> anyhow::Result<()> {
  let _serial = lock_translate_hold();
  let release = tempfile::tempdir()?;
  let release_file = release.path().join("release");
  let script = format!(
    "printf '%s\\n' '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; {}",
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}}),
    release_file.display(),
    result_script("finished after the stop"),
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
    .context("the live run is recorded")?;
  let pid = run.pid.context("the agent's identity is recorded before its first line")?;
  guard.track(pid);
  cut.stack.features.services.startup_stop.cancel();
  TRANSLATE_HOLD.release();

  runtime.block_on(async {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let run = cut
      .stack
      .store()
      .read_run_sync(&cut.worker_id, &cut.run_id)?
      .context("the live run is recorded")?;
    assert_eq!(run.pid, Some(pid));
    assert!(
      run.started_at.is_some() && run.ended_at.is_none() && run.exit_code.is_none(),
      "{run:?}"
    );
    let pid_start = run.pid_start.clone().context("the live run records its start tick")?;
    let stat = identity::read_pid_stat(pid).filter(|stat| stat.pid_start == pid_start);
    assert!(
      stat.is_some_and(|stat| stat.state != "Z"),
      "the agent keeps running after the SIGTERM stop"
    );
    assert_cut_launch_facts(&cut)?;
    std::fs::write(&release_file, "")?;
    assert_eq!(
      wait_for_run(&cut.stack, &guard, &cut.worker_id, &cut.run_id).await?,
      RunOutcomeKind::Success
    );
    let run = cut
      .stack
      .store()
      .read_run_sync(&cut.worker_id, &cut.run_id)?
      .context("the run is recorded")?;
    assert_eq!(run.pid, Some(pid), "the run keeps its agent to the end");
    anyhow::Ok(())
  })
}

/// A launch that passed its stop check before a SIGTERM stop began, and reaches its agent start after the stop began.
/// The start is refused before the agent process exists, so no agent runs and the run keeps no process, no end and no
/// terminal fact. Its task stays open, and the next boot launches the run once.
#[test]
#[ignore = "integration"]
fn a_launch_the_sigterm_stop_reaches_before_its_agent_starts_refuses_the_start_and_runs_at_the_next_boot()
-> anyhow::Result<()> {
  let marker_dir = tempfile::tempdir()?;
  let marker = marker_dir.path().join("agent-started");
  let script = format!("touch '{}'; {}", marker.display(), result_script("never runs"));
  let runtime = server_runtime()?;
  let cut = runtime.block_on(async {
    let cut = dispatched_worker(HELD_REFUSED_TYPE, &script, false).await?;
    wait_entered(&REFUSED_BUILD_HOLD)?;
    anyhow::Ok(cut)
  })?;
  cut.stack.features.services.startup_stop.cancel();
  REFUSED_BUILD_HOLD.release();
  runtime
    .block_on(settle_until(|| Ok(!cut.stack.adapter.drives_a_run_of_for_test(&cut.worker_id))))?;
  drop(runtime);

  let run = cut
    .stack
    .store()
    .read_run_sync(&cut.worker_id, &cut.run_id)?
    .context("the refused run is recorded")?;
  assert_eq!(
    (run.pid, run.started_at, run.ended_at, run.exit_code),
    (None, None, None, None),
    "{run:?}"
  );
  assert!(!marker.exists(), "no agent started after the stop began");
  assert_cut_launch_facts(&cut)?;

  server_runtime()?.block_on(async {
    let guard = ProcessGroupGuard::new();
    let scripts = Scripts::new(vec![result_script("relaunched"), result_script("report noted")]);
    let next = boot_after_cut(&cut, &scripts, &guard, |_| Ok(())).await?;
    let run =
      next.store().read_run_sync(&cut.worker_id, &cut.run_id)?.context("the run is recorded")?;
    assert!(run.pid.is_some(), "the next boot launched the refused run: {run:?}");
    anyhow::Ok(())
  })
}

/// A run the low-disk check holds, whose space returns during a SIGTERM stop, starts nothing: the held pass's start
/// goes through the stop gate, so the run keeps no process and its task stays open. The next start launches it once.
#[test]
#[ignore = "integration"]
fn a_held_run_whose_space_returns_during_a_sigterm_stop_starts_nothing_and_the_next_boot_launches_it_once()
-> anyhow::Result<()> {
  let marker_dir = tempfile::tempdir()?;
  let marker = marker_dir.path().join("agent-started");
  let script = format!("touch '{}'; {}", marker.display(), result_script("never runs"));
  let runtime = server_runtime()?;
  let cut = runtime.block_on(async {
    // A quick-edit run, which the configured floor holds and which spawns no reviewer run. A repo-less script run is
    // held only below its own 2 GiB floor, and an implement run spawns a reviewer run after it.
    let quick_edit = TaskSpec {
      goal: task_spec_markdown("synthetic worker task"),
      task_type: Some(TaskType::QuickEdit),
      ..TaskSpec::default()
    };
    let AdmittedWorker { stack, manager_id, worker_id } =
      admitted_worker(BACKEND_TYPE, &script, quick_edit).await?;
    stack.set_min_free_disk_gib(i64::MAX)?;
    stack.dispatch.dispatch_pending(&worker_id).await?;
    settle_until(|| Ok(stack.run_records(&worker_id)?.len() == 1)).await?;
    let run_id = stack.run_records(&worker_id)?[0].id.clone();
    let key = (worker_id.clone(), run_id.clone());
    settle_until(|| Ok(stack.adapter.held_runs().contains(&key))).await?;
    anyhow::Ok(DispatchedWorker { stack, manager_id, worker_id, run_id })
  })?;
  cut.stack.features.services.startup_stop.cancel();
  cut.stack.set_min_free_disk_gib(0)?;
  runtime.block_on(async {
    cut.stack.adapter.start_held_runs(UtcDateTime::now()).await?;
    // A start that the pass made would reach its agent within this grace; the runtime's drop would end it first.
    tokio::time::sleep(Duration::from_millis(200)).await;
    anyhow::Ok(())
  })?;
  drop(runtime);

  let run = cut.stack.store().read_run_sync(&cut.worker_id, &cut.run_id)?;
  let run = run.context("the held run is recorded")?;
  assert_eq!((run.pid, run.started_at), (None, None), "the held run starts no process: {run:?}");
  assert!(!marker.exists(), "no agent started after the stop began");
  assert_cut_launch_facts(&cut)?;

  server_runtime()?.block_on(async {
    let guard = ProcessGroupGuard::new();
    let scripts = Scripts::new(vec![result_script("relaunched"), result_script("report noted")]);
    let next = boot_after_cut(&cut, &scripts, &guard, |_| Ok(())).await?;
    assert_eq!(next.run_records(&cut.worker_id)?.len(), 1, "the next start launches it once");
    anyhow::Ok(())
  })
}
