use super::*;
use crate::later_run::EndSource;

impl TaskExecutionAdapter {
  #[allow(clippy::too_many_arguments)]
  pub(super) async fn finalize_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    exit_code: i32,
    error: &str,
    ended_at: Option<UtcDateTime>,
    source: EndSource,
  ) -> anyhow::Result<String> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let run_dir = self.features.store.run_dir(session_id, run_id);
    let raw_path = run_dir.join(run_records::RAW_LOG_NAME);
    let native_session_id =
      crate::native_session::native_session_id(&self.features, &raw_path, option).await?;
    let outcome = if error.is_empty() {
      self.worker_outcome(&run_dir, option).await?
    } else {
      RunOutcomeKind::Failed.as_str().to_string()
    };
    self
      .features
      .store
      .record_observation(
        session_id,
        run_id,
        Map::from_iter([
          (OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(native_session_id)),
          (OBSERVATION_MODEL.to_string(), json!(option.model)),
          (OBSERVATION_RAW_LOG_REF.to_string(), json!(raw_path.to_string_lossy())),
          (
            OBSERVATION_EVENTS_REF.to_string(),
            json!(run_dir.join(run_records::RUN_EVENTS_NAME).to_string_lossy()),
          ),
          (OBSERVATION_RESULT_REF.to_string(), json!(raw_path.to_string_lossy())),
        ]),
      )
      .await?;
    let outcome_kind = RunOutcomeKind::parse(&outcome)
      .unwrap_or_else(|| unreachable!("worker outcome comes from a durable run result"));
    let mut finish = RunOutcome::new(outcome_kind);
    finish.exit_code = Some(if error.is_empty() { exit_code } else { -1 });
    finish.ended_at = ended_at;
    // A requested stop explains the end, so it is not reported as unseen.
    let drained = source == EndSource::Recovered
      && !self.features.store.run_stop_requested(session_id, run_id)?;
    finish.error = run_error::worker_error_text(&run_dir, error, exit_code, drained).await?;
    if let Err(finish_error) = self.dispatch.finish_run(session_id, run_id, finish).await {
      tracing::error!(
        target: "charliebot_tasks",
        session_id,
        run_id,
        error = %finish_error,
        "run_finish_record_failed: the run's terminal record is not persisted, and queued input may stay blocked"
      );
      return Err(finish_error.into());
    }
    let durable = self.terminal_outcome(session_id, run_id)?.unwrap_or(outcome);
    if !error.is_empty() {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %error.chars().take(500).collect::<String>(), "task_run_error");
    }
    Ok(durable)
  }
}
