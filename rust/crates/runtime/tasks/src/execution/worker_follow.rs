//! The resume of a worker run that a recovery pass re-attaches or drains. The caller says how long the resume waits
//! (`ResumeWait`). The after-port drain of a dead run waits only until the run's follow has started: the follow then
//! runs as a task of its own, so the pass does not wait for the relaunched turn to end, and the task records the run's
//! end the way it records the end of any running worker. A live re-attach waits for the whole follow.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::start_gate::StartRefusedByStop;
use charliebot_core::config::BackendOption;
use charliebot_services::backend::Env;
use charliebot_services::hooks::ReattachHold;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::{self, OBSERVATION_NATIVE_SESSION_ID, RunRecord};
use serde_json::{Map, json};
use tokio::sync::oneshot::{self, Receiver, Sender};
use tokio::task::JoinHandle;

use super::process_identity;
use super::support::worker_binding;
use super::{TaskExecutionAdapter, is_out_of_space_error};
use crate::later_run::EndSource;
use crate::worker::{Worker, WorkerSpec};

/// A recovery resume of a worker run: the run and its backend, and how its process is judged live.
pub(crate) struct WorkerResume {
  pub(crate) meta: SessionMetadata,
  pub(crate) run: RunRecord,
  pub(crate) option: BackendOption,
  pub(crate) is_alive: Arc<dyn Fn() -> bool + Send + Sync>,
  pub(crate) ended_at: Option<UtcDateTime>,
  pub(crate) source: EndSource,
}

/// How long a resume of a worker run waits before it returns to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResumeWait {
  /// Returns once the run's follow has started; the follow keeps running as a task of its own. Only the after-port
  /// drain of a dead run waits this way, so the pass never waits for an agent turn to end.
  UntilFollowStarts,
  /// Returns once the run's follow has ended, as a live re-attach has always waited.
  UntilFollowEnds,
}

impl TaskExecutionAdapter {
  /// Resumes a worker run and returns whether a follow task took over the run's `resume_follows` pair and `hold`.
  /// Under `UntilFollowStarts` the follow task holds both until the follow ends: the call returns true once the task
  /// has started, an error before that is returned, and an error after it is recorded by the task. Under
  /// `UntilFollowEnds` the follow runs inline and the call returns false with the follow's error, if any.
  pub(crate) async fn resume_worker_run(
    &self,
    resume: WorkerResume,
    hold: ReattachHold,
    wait: ResumeWait,
  ) -> anyhow::Result<bool> {
    let session_id = resume.meta.id.as_str();
    let run_id = resume.run.id.as_str();
    let run_dir = self.features.store.run_dir(session_id, run_id);
    let held_native_id = match resume.run.native_session_id.as_deref() {
      Some(native_id) => Some(native_id.to_string()),
      None => {
        crate::native_session::native_session_id(
          &self.features,
          &run_dir.join(run_records::RAW_LOG_NAME),
          &resume.option,
        )
        .await?
      }
    };
    if resume.run.native_session_id.is_none()
      && let Some(native_id) = held_native_id.as_deref()
    {
      self
        .features
        .store
        .record_observation(
          session_id,
          run_id,
          Map::from_iter([(OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(native_id))]),
        )
        .await?;
    }
    let mut thread = worker_binding(run_id, session_id, &resume.run);
    let lifecycle = self.features.hooks.lifecycle_for(&resume.option.backend_type)?;
    lifecycle.assign_thread_native_id(&mut thread, held_native_id.as_deref());
    let record = process_identity::record_spawned_process(
      Arc::clone(&self.features),
      session_id.to_string(),
      run_id.to_string(),
    );
    let mut worker = Worker::new(
      Arc::clone(&self.features),
      WorkerSpec {
        thread,
        working_dir: resume
          .run
          .worktree_path
          .as_deref()
          .map_or_else(|| run_dir.clone(), PathBuf::from),
        events_log: run_dir.join(run_records::RUN_EVENTS_NAME),
        task_description: String::new(),
        cfg: self.features.config.get()?,
        backend_option: Some(resume.option.clone()),
        extra_env: Env::new(),
        on_spawned: Some(record),
        instructions_content: None,
        session_meta: Some(resume.meta.clone()),
        held_native_id,
        run_kind: resume.run.kind,
        completion: Arc::clone(&self.completion),
      },
    )?;
    // A process this resume spawns, a relaunch included, gets the environment of a fresh run of the session: its
    // session id, cgroup and run token. The environment is built at the spawn, so a live re-attach that only follows
    // its process needs no run-token key.
    let (adapter, agent, run) = (self.clone(), resume.meta.name.clone(), resume.run.clone());
    let (session, run_key) = (session_id.to_string(), run_id.to_string());
    worker.set_run_env(Arc::new(move || Ok(adapter.child_env(&session, &run_key, &agent, &run)?)));
    let store = Arc::clone(&self.features.store);
    let session_id_owned = session_id.to_string();
    worker.set_pool(Arc::clone(&self.pool));
    worker.set_on_session_event(Arc::new(move |event| {
      let store = Arc::clone(&store);
      let session_id = session_id_owned.clone();
      Box::pin(async move {
        store.deliver_to_successor(&session_id, event).await?;
        Ok(())
      })
    }));
    match wait {
      ResumeWait::UntilFollowEnds => {
        self.finish_resumed_worker(&worker, resume).await?;
        Ok(false)
      }
      ResumeWait::UntilFollowStarts => {
        let (started, follow_started) = oneshot::channel();
        let follow = tokio::spawn(follow_worker_run(self.clone(), worker, resume, hold, started));
        settle_follow(follow_started, follow).await?;
        Ok(true)
      }
    }
  }
}

/// Waits for the follow to start, or for the follow task to end before it starts. The start is checked first: a follow
/// that fails after it started reaches its own end handling, not the pass.
async fn settle_follow(
  started: Receiver<()>,
  follow: JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<()> {
  let mut follow = follow;
  tokio::select! {
    biased;
    Ok(()) = started => Ok(()),
    joined = &mut follow => {
      joined.context("joining the follow of a resumed worker run")??;
      Ok(())
    }
  }
}

/// The follow task of a resumed worker run that the pass does not wait on. It signals the start before any other work,
/// follows the run to its end, and records an error that ends the follow, since no caller waits for it. Then it
/// releases the run's `resume_follows` pair and the reattach `hold`.
async fn follow_worker_run(
  adapter: TaskExecutionAdapter,
  worker: Worker,
  resume: WorkerResume,
  hold: ReattachHold,
  started: Sender<()>,
) -> anyhow::Result<()> {
  let session_id = resume.meta.id.clone();
  let run_id = resume.run.id.clone();
  // The pass waits for this signal only. A dropped receiver means the pass stopped waiting, and the follow still runs.
  let _ = started.send(());
  let result = adapter.finish_resumed_worker(&worker, resume).await;
  if let Err(error) = &result {
    tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_resume_follow_failed");
    adapter.record_resume_refusal(&session_id, &run_id, error);
    if is_out_of_space_error(error.as_ref()) {
      adapter.start_run_end_landing_retry(&session_id, Some(&run_id));
    }
  }
  adapter
    .recovery
    .resume_follows
    .lock()
    .expect("resume follow set is not poisoned")
    .remove(&(session_id, run_id));
  drop(hold);
  result
}

impl TaskExecutionAdapter {
  /// Follows the resumed worker to its end, then records the end as the end of any running worker.
  async fn finish_resumed_worker(
    &self,
    worker: &Worker,
    resume: WorkerResume,
  ) -> anyhow::Result<()> {
    let session_id = resume.meta.id.as_str();
    let run_id = resume.run.id.as_str();
    let process_result = worker.resume(Arc::clone(&resume.is_alive)).await;
    // The stop refused a relay's start: the run has no end, and the next boot launches it.
    if let Err(error) = &process_result
      && error.downcast_ref::<StartRefusedByStop>().is_some()
    {
      return self.clear_refused_start(session_id, run_id, error).await;
    }
    if self.features.store.run_has_terminal_outcome(session_id, run_id)? {
      return Ok(());
    }
    if process_result.is_err() {
      // A re-attached process, or a relay that replaced it, can outlive the error that ended the run; the end handling
      // must not leave the newest process running.
      process_identity::terminate_latest_process(&self.features, session_id, run_id).await?;
    }
    self
      .end_worker_run(
        &resume.meta,
        &resume.run,
        &resume.option,
        process_result,
        resume.ended_at,
        resume.source,
      )
      .await
  }
}

#[cfg(test)]
mod tests {
  use std::future::pending;

  use anyhow::anyhow;

  use super::*;

  #[tokio::test]
  async fn settle_returns_once_the_follow_starts_while_it_still_runs() -> anyhow::Result<()> {
    let (signal, follow_started) = oneshot::channel();
    let follow = tokio::spawn(async move {
      signal.send(()).map_err(|()| anyhow!("the resume stopped waiting"))?;
      pending::<()>().await;
      Ok(())
    });
    settle_follow(follow_started, follow).await?;
    Ok(())
  }

  #[tokio::test]
  async fn settle_returns_an_error_that_ends_the_follow_before_it_starts() -> anyhow::Result<()> {
    let (signal, follow_started) = oneshot::channel::<()>();
    let follow = tokio::spawn(async move {
      drop(signal);
      Err(anyhow!("the follow failed before it started"))
    });
    let error =
      settle_follow(follow_started, follow).await.expect_err("the follow's error reaches the pass");
    assert!(format!("{error:#}").contains("the follow failed before it started"), "{error:#}");
    Ok(())
  }

  #[tokio::test]
  async fn settle_leaves_an_error_after_the_start_to_the_follow() -> anyhow::Result<()> {
    let (signal, follow_started) = oneshot::channel();
    let follow = tokio::spawn(async move {
      signal.send(()).map_err(|()| anyhow!("the resume stopped waiting"))?;
      Err(anyhow!("the follow failed after it started"))
    });
    settle_follow(follow_started, follow).await?;
    Ok(())
  }
}
