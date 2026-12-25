//! The takeover of the improve loops whose server is gone. At startup each running loop is given to this process, and
//! its controller goes on once the port is open. The durable records say where: the newest iteration Run on the loop's
//! child names the iteration and its attempt. The controller runs that iteration's steps again. Each step is stable:
//! the Run is followed rather than relaunched, and the report, the final report and the close land once by their ids.
//! A loop that cannot be taken over is marked `interrupted` and its owner is told why.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::parallel_walk;
use charliebot_core::str_methods::take_chars;
use charliebot_services::Late;
use charliebot_services::lifespan::spawn_after_port;
use charliebot_services::sequence::SequenceTree;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_tasks::git;
use charliebot_tasks::recovery;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::json;

use crate::LOG_TARGET;
use crate::command::{self, ImproveState, LoopStatus};
use crate::judgment::{self, RUNNER_FALLBACK_REPORT_MARKER};
use crate::landing;
use crate::reentry::{self, Resume};
use crate::sequence::{
  self, IMPROVE_COMPLETED, IMPROVE_FAILED, IMPROVE_ITERATION_COMPLETED, IMPROVE_STOPPED, LoopSpec,
};
use crate::target_check;

/// The switch helper reads this line in the target release's tree: a release that holds it takes over running loops,
/// so a restart to that release need not wait for them (`switch_helper/scan.rs`).
pub const RESUMES_LOOPS_AFTER_RESTART: bool = true;

/// One loop this process took over.
pub struct Takeover {
  pub session_id: String,
  pub loop_id: i64,
  pub iterations: i64,
  pub goal: String,
  pub uncounted: bool,
}

/// Takes over, or marks interrupted, every running loop of a server that is gone, and closes what ended. A loop under
/// this process's pid is left alone: its controller is live. Runs before the port opens.
pub async fn reconcile_interrupted_sequences(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  boot_pid: Option<i64>,
) -> anyhow::Result<Vec<Takeover>> {
  let stop = tree.startup_stop();
  let pid = boot_pid.unwrap_or_else(|| i64::from(std::process::id()));
  let sessions_dir = cfg.sessions_dir();
  let mut takeovers = Vec::new();
  if !sessions_dir.is_dir() {
    return Ok(takeovers);
  }
  let mut session_dirs = Vec::new();
  for entry in std::fs::read_dir(&sessions_dir)? {
    if stop.is_cancelled() {
      return Ok(takeovers);
    }
    session_dirs.push(entry?.path());
  }
  session_dirs.sort();
  // Only a session directory with a loops directory holds a loop. The stats that find those directories read nothing
  // the repairs below write, so they run in parallel before the repairs.
  let Some(holds_loops) =
    parallel_walk::map_until(&session_dirs, &|| stop.is_cancelled(), |session_dir| {
      session_dir.is_dir() && command::loops_dir_of(session_dir).is_dir()
    })
  else {
    return Ok(takeovers);
  };
  for (session_dir, holds_loops) in session_dirs.into_iter().zip(holds_loops) {
    if stop.is_cancelled() {
      return Ok(takeovers);
    }
    if !holds_loops {
      continue;
    }
    let session_id =
      session_dir.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_string();
    let mut loop_ids = Vec::new();
    for entry in std::fs::read_dir(command::loops_dir_of(&session_dir))? {
      let Ok(entry) = entry else { continue };
      if !entry.path().join(command::STATE_FILE).exists() {
        continue;
      }
      if let Some(loop_id) = entry.file_name().to_str().and_then(|name| name.parse::<i64>().ok()) {
        loop_ids.push(loop_id);
      }
    }
    loop_ids.sort_unstable();
    for loop_id in loop_ids {
      if stop.is_cancelled() {
        return Ok(takeovers);
      }
      let child_id = sequence::improve_child_id(&session_id, loop_id);
      if crate::foreign_runs::child_has_foreign_run(tree, &child_id)? {
        continue;
      }
      if let Some(state) = command::load_loop_state(cfg, &session_id, loop_id)?
        && state.server_pid != Some(pid)
      {
        takeovers.extend(take_over(cfg, tree, &session_id, state, pid).await?);
      }
      // The startup pass is the close step's crash-window repair. It returns by itself for loops still running or busy.
      sequence::close_ended_loop_child(tree, cfg, &session_id, loop_id).await;
    }
  }
  Ok(takeovers)
}

/// Whether the session's active lock names `loop_id`: its controller had not finished the loop.
fn lock_names(cfg: &CharlieBotConfig, session_id: &str, loop_id: i64) -> bool {
  let lock = command::active_lock_path(cfg, session_id);
  lock.is_file() && command::read_active_lock_loop_id(&lock).is_ok_and(|named| named == loop_id)
}

/// Gives one loop of a gone server to this process when it is unfinished: `running`, or `stopped` with its lock still
/// held. Any other ended loop only drops a lock it left behind.
async fn take_over(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  session_id: &str,
  mut state: ImproveState,
  pid: i64,
) -> anyhow::Result<Option<Takeover>> {
  let loop_id = state.loop_id;
  let locked = lock_names(cfg, session_id, loop_id);
  match state.status {
    LoopStatus::Running => {}
    LoopStatus::Stopped if locked => {}
    _ => {
      if locked {
        command::clear_active_loop_lock(cfg, session_id)?;
      }
      return Ok(None);
    }
  }
  let recorded_pid = state.server_pid;
  if finish_reported_end(cfg, tree, session_id, &mut state).await? {
    return Ok(None);
  }
  let takeover = match plan_takeover(cfg, tree, session_id, &state).await {
    Ok(takeover) => takeover,
    Err(error) => {
      interrupt(cfg, tree, session_id, state, &format!("{error:#}")).await?;
      return Ok(None);
    }
  };
  state.server_pid = Some(pid);
  command::save_loop_state(cfg, session_id, &state)?;
  std::fs::write(command::active_lock_path(cfg, session_id), format!("{loop_id}\n"))
    .context("write the active loop lock")?;
  tracing::info!(target: LOG_TARGET, session = session_id, loop_id, recorded_pid, "improve_sequence_taken_over");
  Ok(Some(takeover))
}

/// A loop whose final report is already delivered only lacks its terminal status: that is written from the report.
async fn finish_reported_end(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  session_id: &str,
  state: &mut ImproveState,
) -> anyhow::Result<bool> {
  let id = reentry::final_report_id(session_id, state.loop_id);
  let Some(report) = tree.successor_event(session_id, &id)? else {
    return Ok(false);
  };
  let report = report.to_value();
  state.status = match report["type"].as_str() {
    Some(IMPROVE_COMPLETED) => LoopStatus::Completed,
    Some(IMPROVE_STOPPED) => LoopStatus::Stopped,
    _ if report["error"].is_string() => {
      state.end_error = report["error"].as_str().map(str::to_string);
      LoopStatus::Failed
    }
    _ if report["reason"].is_string() && report["withheld_run_id"].is_null() => LoopStatus::Failed,
    _ => LoopStatus::Blocked,
  };
  command::save_loop_state(cfg, session_id, state)?;
  command::clear_active_loop_lock(cfg, session_id)?;
  Ok(true)
}

/// What the takeover of an unfinished loop needs. An error is the reason the loop cannot be taken over.
async fn plan_takeover(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  session_id: &str,
  state: &ImproveState,
) -> anyhow::Result<Takeover> {
  let loop_id = state.loop_id;
  let child_id = sequence::improve_child_id(session_id, loop_id);
  anyhow::ensure!(tree.load_meta(&child_id).await?.is_some(), "its worker task was never created");
  anyhow::ensure!(tree.task_state(&child_id)? == "open", "its worker task is closed");
  command::read_loop_goal(&command::loop_dir(cfg, session_id, loop_id))?;
  anyhow::ensure!(state.backend.is_some(), "its state records no backend");
  anyhow::ensure!(
    Path::new(&state.repo_path).is_dir(),
    "its repository {} is missing",
    state.repo_path
  );
  let (iterations, uncounted) = match state.iterations {
    Some(iterations) => (iterations, false),
    None => match announced_total(tree, session_id, &child_id)? {
      Some(total) => (total, false),
      None => {
        let newest = newest_iteration(tree, &child_id)?.context(
          "it started under a server version that did not record its iteration count, and none had started",
        )?;
        (newest, true)
      }
    },
  };
  Ok(Takeover {
    session_id: session_id.to_string(),
    loop_id,
    iterations,
    goal: state.goal.clone(),
    uncounted,
  })
}

/// The iteration count that an earlier iteration's progress event named.
fn announced_total(
  tree: &dyn SequenceTree,
  session_id: &str,
  child_id: &str,
) -> anyhow::Result<Option<i64>> {
  Ok(tree.load_events_sync(session_id)?.iter().rev().find_map(|event| {
    (event.get("type").and_then(CompactValue::as_str) == Some(IMPROVE_ITERATION_COMPLETED)
      && event.get(crate::wire::CHILD_SESSION_ID).and_then(CompactValue::as_str) == Some(child_id))
    .then(|| event.get("total_iterations").and_then(CompactValue::as_i64))
    .flatten()
  }))
}

fn iteration_runs(tree: &dyn SequenceTree, child_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  let mut runs = tree.list_run_records_sync(child_id)?;
  runs.retain(|run| run.kind == RunKind::Iteration);
  Ok(runs)
}

fn newest_iteration(tree: &dyn SequenceTree, child_id: &str) -> anyhow::Result<Option<i64>> {
  Ok(
    iteration_runs(tree, child_id)?
      .iter()
      .filter_map(|run| run.sequence_ref.as_ref().map(|seq| seq.position))
      .max(),
  )
}

/// The Run of one attempt of an iteration, when it was registered.
fn attempt_run<'a>(
  runs: &'a [RunRecord],
  child_id: &str,
  loop_id: i64,
  iteration: i64,
  attempt: i64,
) -> Option<&'a RunRecord> {
  let id = control_events::stable_run_id(
    child_id,
    &sequence::iteration_run_request_id(loop_id, iteration, attempt),
  );
  runs.iter().find(|run| run.id == id)
}

/// Where the taken-over loop starts: its newest iteration and that iteration's newest attempt, with the summaries of
/// the iterations before it as their judgment gave them.
async fn resume_point(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  takeover: &Takeover,
) -> anyhow::Result<Resume> {
  let loop_id = takeover.loop_id;
  let child_id = sequence::improve_child_id(&takeover.session_id, loop_id);
  let runs = iteration_runs(tree, &child_id)?;
  let state = command::require_loop_state(cfg, &takeover.session_id, loop_id)?;
  let Some(newest) = newest_iteration(tree, &child_id)? else {
    return Ok(Resume { taken_over: true, uncounted: takeover.uncounted, ..Resume::default() });
  };
  // Attempts count over the whole loop between two judged iterations, so the newest iteration's may not start at 0.
  let attempt = (0..=runs.len() as i64)
    .rev()
    .find(|attempt| attempt_run(&runs, &child_id, loop_id, newest, *attempt).is_some())
    .unwrap_or(0);
  // The first Run of each iteration, then the tip it began from.
  let mut starts = Vec::new();
  for iteration in 1..=newest {
    let judged = (0..=runs.len() as i64)
      .rev()
      .find_map(|attempt| attempt_run(&runs, &child_id, loop_id, iteration, attempt));
    let tip = match judged.and_then(|run| run.started_at) {
      Some(started_at) => {
        landing::tip_at(Path::new(&state.repo_path), &state.work_branch, started_at).await
      }
      None => String::new(),
    };
    starts.push(tip);
  }
  let loop_dir = command::loop_dir(cfg, &takeover.session_id, loop_id);
  let mut summaries = Vec::new();
  for iteration in 1..newest {
    let path = command::iteration_report_path(&loop_dir, iteration);
    if !path.is_file() {
      continue;
    }
    let text =
      std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    if let Some(fallback) = text.strip_prefix(RUNNER_FALLBACK_REPORT_MARKER) {
      summaries.push(target_check::with_check_report(fallback, &loop_dir, iteration)?);
      continue;
    }
    let index = (iteration - 1) as usize;
    let (before, after) = (&starts[index], &starts[index + 1]);
    let commits = commit_count(Path::new(&state.repo_path), before, after).await;
    let validity = judgment::iter_report_validity(&path, iteration, commits)?;
    let summary = if validity.is_valid() {
      take_chars(&text, 500)
    } else {
      judgment::invalid_iteration_summary(
        iteration,
        validity.reason().unwrap_or_default(),
        commits,
        before,
        after,
        &path,
      )
    };
    summaries.push(target_check::with_check_report(&summary, &loop_dir, iteration)?);
  }
  Ok(Resume {
    taken_over: true,
    iteration: newest,
    attempt,
    summaries,
    uncounted: takeover.uncounted,
  })
}

async fn commit_count(repo: &Path, before: &str, after: &str) -> i64 {
  if before.is_empty() || after.is_empty() {
    return 0;
  }
  git::git_rev_list_count(repo, &format!("{before}..{after}")).await.unwrap_or(0)
}

/// Marks a loop that cannot be taken over `interrupted` and tells its owner why. The report goes first, so a restart
/// between the two steps does not lose it.
async fn interrupt(
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  session_id: &str,
  mut state: ImproveState,
  reason: &str,
) -> anyhow::Result<()> {
  let loop_id = state.loop_id;
  if tree.load_meta(session_id).await?.is_some() {
    reentry::deliver_final_report(
      tree,
      session_id,
      loop_id,
      json!({
        "type": IMPROVE_FAILED,
        "goal": state.goal,
        "error": format!(
          "Improve loop {loop_id} was interrupted by a server restart and could not be taken over: {reason}. Its state is marked interrupted. Restart the loop explicitly if you want it to continue."
        ),
      }),
    )
    .await?;
  }
  state.status = LoopStatus::Interrupted;
  command::save_loop_state(cfg, session_id, &state)?;
  command::clear_active_loop_lock(cfg, session_id)?;
  tracing::warn!(target: LOG_TARGET, session = session_id, loop_id, reason, "improve_sequence_interrupted");
  Ok(())
}

/// Starts the controller of each taken-over loop once the port is open.
pub(crate) fn spawn_takeovers(tasks: &Late<TaskRuntime>, takeovers: Vec<Takeover>) {
  if takeovers.is_empty() {
    return;
  }
  let tasks: Arc<TaskRuntime> = tasks.get();
  let features = Arc::clone(&tasks.features);
  spawn_after_port(
    "improve_resume",
    Box::pin(async move {
      for takeover in takeovers {
        let tasks = Arc::clone(&tasks);
        tokio::spawn(async move {
          if let Err(error) = run_takeover(&tasks, &takeover).await {
            tracing::error!(target: LOG_TARGET, session = takeover.session_id, loop_id = takeover.loop_id, error = format!("{error:#}").as_str(), "improve_sequence_resume_failed");
          }
        });
      }
      Ok(())
    }),
    features,
  );
}

/// Runs one taken-over loop to its end.
pub async fn run_takeover(tasks: &TaskRuntime, takeover: &Takeover) -> anyhow::Result<()> {
  let cfg = tasks.features.config.get()?;
  let tree = recovery::sequence_tree(&tasks.features, &tasks.adapter)?;
  let child_id = sequence::improve_child_id(&takeover.session_id, takeover.loop_id);
  let spec = LoopSpec {
    session_id: &takeover.session_id,
    loop_id: takeover.loop_id,
    iterations: takeover.iterations,
    child_id: &child_id,
    goal: &takeover.goal,
  };
  let resume = match resume_point(&cfg, &tree, takeover).await {
    Ok(resume) => resume,
    Err(error) => {
      let state = command::require_loop_state(&cfg, &takeover.session_id, takeover.loop_id)?;
      interrupt(&cfg, &tree, &takeover.session_id, state, &format!("{error:#}")).await?;
      sequence::close_ended_loop_child(&tree, &cfg, &takeover.session_id, takeover.loop_id).await;
      return Ok(());
    }
  };
  sequence::resume_improve_sequence(
    &spec,
    resume,
    &cfg,
    &tree,
    &tasks.features.services.repo_root,
    &tasks.pool,
    &tasks.adapter,
  )
  .await;
  Ok(())
}
